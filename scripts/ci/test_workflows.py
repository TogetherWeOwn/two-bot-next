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
    "codeql.yml": {"analyze"},
    # The nextest branch adds its required lane; main adds the production schema gate.
    # The inventory pin must retain both changes.
    "check.yml": {"check", "audio-receive", "parity-docs", "job-inputs", "container-inputs", "container",
                  "worker", "supply-chain", "ci-ok", "ci-evidence",
                  # `check` is now the lint lane; the test steps it used to
                  # carry run in these parallel lanes, all gated by ci-ok.
                  # The HARD patch-coverage measurement is sharded: the plan
                  # selects the legs, the shard matrix runs them, and
                  # `patch-coverage` merges and gates, so the unit-test signal
                  # and the coverage verdict fail independently.
                  "rust-tests", "coverage-plan", "coverage-shard",
                  "coverage-build", "coverage-archive-shard",
                  "patch-coverage", "ignored-db-stores", "ignored-db-runtime",
                  # Compile-only libFuzzer build, gated by ci-ok like the Rust lanes.
                  "fuzz-compile",
                  # Promoted nextest lane (shared reusable), gated by ci-ok
                  # like the Rust lanes.
                  "nextest", "db-compatibility"},
    STAGING_SOAK: {"begin", "voice", "finish"},
    "deploy-production.yml": {"guard", "schema-gate", "roles-gate", "soak", "staging-soak-evidence", "recheck",
                              "promotion-skipped", "production", "release-plan", "release-prepare", "release-apply", "release-recover",
                              "release-reconcile", "capture-index"},
    "deploy-music-production.yml": {"guard", "staging", "production"},
    "deploy-music-staging.yml": {"qualify"},
    "test-site-sweep.yml": {"sweep", "sweep-db"},
    "deploy-staging.yml": {"deploy", "schema-gate", "roles-gate", "soak-hold", "voice-synthetic", "help-embed-synthetic",
                           "user-flow-synthetic", "pinned-history-guard", "certify-promotion",
                           "staging-use-release"},
    "nightly.yml": {"changes", "pipeline-benchmark", "advisories", "sweep-plan",
                    "sweep-partition", "sweep-guarded", "sweep-docs", "sweep"},
    "pipeline-benchmark.yml": {"benchmark", "capture-budget"},
    "mutation.yml": {"rust-mutation", "python-mutation", "worker-mutation"},
    "release.yml": {"sbom-target", "release-sbom", "verify-sbom", "attach-sbom", "verdict"},
    # Daily digest release (docs/releases.md): at most one vYYYY.MDD.P tag a day,
    # plus the missing-digest alert; pinned shape below.
    "daily-digest.yml": {"digest", "alert"},
    "staging-migrate.yml": {"plan", "claim", "apply"},
    "staging-migrate-reviewed.yml": {"authorize", "plan", "apply"},
    "production-migrate.yml": {"plan", "claim", "apply"},
    "production-statbot-backfill.yml": {"guard", "backfill"},
    "deploy-production-recovery.yml": {"fence", "inverse", "restore"},
    "deploy-production-interrupted.yml": {"admit", "database", "restart"},
    # On-demand staging automatic recovery proof plus the manual Worker-only drill.
    "staging-rollback-drill.yml": {"drill", "proof", "alert"},
    # Container-image backout/restore drill: manual, staging-only, pinned shape below.
    "staging-container-drill.yml": {"container-drill"},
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
    # Manual gradual-promote proof caller (passive until the synthetic
    # fixture lands); pinned shape below.
    "gradual-promote-proof.yml": {"proof"},
    "supply-chain.yml": {"pr-lint", "gitleaks", "pr-size-gate"},
    "pr-evidence.yml": {"pr-evidence"},
    # TOG-10893: read-only SBOM inventory/gates shared by the PR dry-run and releases.
    # `image` builds/scans the untrusted ref with pinned actions only; `verify`
    # runs the local validation/evidence/preflight scripts without ever
    # checking out inputs.ref (CodeQL cache-poisoning gate).
    "sbom.yml": {"image", "verify"},
    # Live staging voice synthetic (docs/voice-synthetic.md); pinned shape below.
    "voice-synthetic.yml": {"staging-window", "synthetic", "staging-use-release", "rerun-refusal"},
    MEASUREMENT: set(MEASUREMENT_GUARDS),
    # Live staging /help embed smoke (docs/staging-help-embed-smoke.md);
    # pinned shape below.
    "help-embed-synthetic.yml": {"staging-window", "help-embed-smoke", "staging-use-release", "rerun-refusal"},
    # Five-minute user-flow synthetic (docs/synthetic-user-flow.md): staging
    # health-contract plus passive production probes; pinned shape below.
    "synthetic-user-flow.yml": {"staging", "prod-passive"},
    # Creator-join slow-burn card filer
    # (docs/runbook.md#alert-voice-join-slow-burn): live staging `tracker`
    # plus the environment-free `fixture` proof job; pinned shape below.
    "slow-burn-tracker.yml": {"tracker", "fixture"},
    # SDLC separation gate (org test-guard reusable, warn mode): one
    # reusable call, least-privilege grant pinned below.
    "test-guard.yml": {"test-guard"},
    # Advisory changed-file review rules; no deploy route or new required gate.
    "review-rules.yml": {"review-rules"},
    # TOG-21027: manual, bounded vote_kick libFuzzer smoke on a GitHub-hosted
    # runner. Read-only, no secrets, no deploy route: the generic
    # deployment/probe scan already passes, so only the inventory pin is needed.
    "vote-kick-fuzz-smoke.yml": {"vote-kick-smoke"},
    # Manual, bounded Helix token parser fuzz smoke; read-only and secret-free.
    "helix-token-fuzz-smoke.yml": {"helix-token-smoke"},
    # SDLC 2.3 CI speed evidence (the shared nextest lane graduated to a
    # required check.yml job): dorny/paths-filter affected-only selection
    # and the minutes-per-merged-PR report.
    "ci-speed.yml": {"changes", "report"},
    # Shared nextest lane, called by check.yml; org-level home is
    # TogetherWeOwn/.github with a pinned SHA like test-guard.
    "reusable-rust-nextest.yml": {"nextest"},
    # The required gate measures and labels in one job. The weekly tally
    # remains a separate read-only reusable call.
    "pr-size.yml": {"pr-size-weekly"},
    # Weekly DORA delivery metrics (docs/dora-metrics.md): the read-only
    # compute job reads 30 days of production Deployments; the main-only
    # publish job commits one JSON file plus a markdown summary to
    # ops/metrics/ on the automation branch with its own job token.
    "dora-metrics.yml": {"metrics", "publish"},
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
    "deploy-music-staging.yml": "5427379eb95c929e7f40d6d0e31418e4deda7684050137c974f1e78948c0adb4",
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
                "/scripts/staging_migrate_reviewed.py\n"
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


def reviewed_migrate_errors(workflow):
    # Pin the reviewed trigger, checkouts, containers, job order, shells and secret scopes.
    encoded = json.dumps(workflow, sort_keys=True, separators=(",", ":")).encode()
    digest = hashlib.sha256(encoded).hexdigest()
    return [] if digest == "d7c6bb3bf299c2178cfe4c966dcce67b07dd6d1a9cbfe09cc7848ba17584bcd5" else [
        "reviewed staging migration workflow contract changed"]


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
        if name == "staging-migrate-reviewed.yml":
            errors.extend(reviewed_migrate_errors(workflow))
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

    def test_guard_job_outputs_bind_the_real_producer_sha_and_skip(self):
        producer = self.producers.GuardBehaviourTests()
        pending = self.producers.workflow_run(status="in_progress", conclusion=None)
        cases = (
            ({"event": "workflow_run", "sha": "", "run_sha": self.SHA,
              "run_conclusion": "success", "run_path": ".github/workflows/deploy-staging.yml",
              "ci-runs": {"total_count": 1, "workflow_runs": [pending]},
              "ci-run": pending}, self.SHA, "ci-pending"),
            ({"event": "schedule", "sha": "", "hold": "2999-01-01T00:00:00Z"},
             self.SHA, "held until 2999-01-01T00:00:00+00:00"),
        )
        for inputs, target, reason in cases:
            with self.subTest(reason=reason):
                code, emitted, _, _, stdout = producer.guard(**inputs)
                self.assertEqual(code, 0, stdout)
                self.assertEqual((emitted["sha"], emitted["skip"]), (target, reason))
                context = self.context(target_sha=target, guard_outputs=emitted)
                self.assertEqual(context["needs.guard.outputs.sha"], target)
                self.assertEqual(context["needs.guard.outputs.skip"], reason)
                self.report(context, reason)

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

    def test_codeql_uploads_both_languages_from_main(self):
        workflow = self.workflows["codeql.yml"]
        self.assertEqual(set(workflow["on"]), {"push", "schedule", "workflow_dispatch"})
        self.assertEqual(workflow["on"]["push"]["branches"], ["main"])
        self.assertTrue({"**/*.rs", "**/*.ts", ".github/workflows/codeql.yml"}
                        .issubset(workflow["on"]["push"]["paths"]))
        job = workflow["jobs"]["analyze"]
        self.assertEqual(job["if"], "github.ref == 'refs/heads/main' && vars.CODEQL_ADVANCED_SETUP == 'true'")
        self.assertEqual(job["name"], "Analyze (${{ matrix.language }})")
        self.assertEqual(job["strategy"]["matrix"], {"language": ["javascript-typescript", "rust"]})
        analysis = job["steps"][-1]
        self.assertTrue(analysis["uses"].startswith("github/codeql-action/analyze@"))
        self.assertNotIn("if", analysis)
        self.assertEqual(analysis["with"], {"category": "/language:${{ matrix.language }}"})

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

    def test_rust_bookworm_job_container_images_are_pinned(self):
        for workflow, jobs in BOOKWORM_JOBS.items():
            for job in jobs:
                with self.subTest(workflow=workflow, job=job):
                    self.assert_bookworm_image(self.workflows, workflow, job)

    def test_primary_cargo_caches_include_compiler_input(self):
        for workflow, job, prefix in CACHE_JOBS:
            with self.subTest(workflow=workflow, job=job):
                self.assert_compiler_cache(self.workflows, workflow, job, prefix)

    def test_dependency_cache_writers_require_main_and_a_missed_restore(self):
        expected = {
            "check.yml": ("worker", "npm-cache"),
            "pipeline-benchmark.yml": ("benchmark", "benchmark-cache"),
            "nightly.yml": ("sweep-plan", "nightly-cache"),
        }
        for workflow, (writer, cache_id) in expected.items():
            with self.subTest(workflow=workflow):
                jobs = self.workflows[workflow]["jobs"]
                saves = [(job_id, step) for job_id, job in jobs.items()
                         for step in job.get("steps", [])
                         if step.get("uses", "").startswith("actions/cache/save@")]
                self.assertEqual([job_id for job_id, _ in saves], [writer])
                save = saves[0][1]
                restore = next(step for step in jobs[writer]["steps"]
                               if step.get("id") == cache_id)
                self.assertTrue(restore["uses"].startswith("actions/cache/restore@"))
                self.assertEqual(save["if"],
                                 "github.ref == 'refs/heads/main'"
                                 f" && steps.{cache_id}.outputs.cache-primary-key != ''"
                                 f" && steps.{cache_id}.outputs.cache-hit != 'true'")
                self.assertEqual(save["with"]["key"],
                                 "${{ steps." + cache_id + ".outputs.cache-primary-key }}")
                self.assertEqual(save["with"]["path"], restore["with"]["path"])
                for job in jobs.values():
                    self.assertFalse(any(step.get("uses", "").startswith("actions/cache@")
                                         for step in job.get("steps", [])))
        worker = self.workflows["check.yml"]["jobs"]["worker"]
        node = next(step for step in worker["steps"]
                    if step.get("uses", "").startswith("actions/setup-node@"))
        self.assertEqual(node["with"]["package-manager-cache"], "false")
        self.assertNotIn("cache", node["with"])
        npm = next(step for step in worker["steps"] if step.get("id") == "npm-cache")
        install = next(step for step in worker["steps"] if step.get("run") == "npm ci")
        self.assertEqual(npm["if"],
                         install["if"] + " && needs.job-inputs.outputs.trusted-cache == 'true'")
        self.assertEqual(npm["with"]["key"],
                         "${{ runner.os }}-worker-npm-${{ hashFiles('wrangler/package-lock.json') }}")
        self.assertEqual(npm["with"]["restore-keys"], "${{ runner.os }}-worker-npm-\n")

    def test_bookworm_image_and_compiler_cache_policy_mutations(self):
        # Exercise the policy independently of the still-unmigrated workflows.
        fixed = deepcopy(self.workflows)
        for workflow, jobs in BOOKWORM_JOBS.items():
            for job in jobs:
                fixed[workflow]["jobs"][job]["container"]["image"] = BOOKWORM_IMAGE
                self.assert_bookworm_image(fixed, workflow, job)
        for workflow, job, prefix in CACHE_JOBS:
            step = next(step for step in fixed[workflow]["jobs"][job]["steps"]
                        if str(step.get("uses", "")).startswith("actions/cache/restore@"))
            step["with"]["key"] = ("${{ runner.os }}-" + prefix +
                                   "-${{ hashFiles('Cargo.lock', 'rust-toolchain.toml') }}")
            self.assert_compiler_cache(fixed, workflow, job, prefix)

        stale = ("rust:bookworm@sha256:"
                 "93ce27a88655056a51dbdd8f5f2d7ddc071c7b0070fb288a37b5a285fc83971e")
        for workflow, jobs in BOOKWORM_JOBS.items():
            for job in jobs:
                for image in (
                    stale,
                    "rust:1.100-bookworm@sha256:" + "0" * 64,
                    "rust:1.99-bookworm@sha256:"
                    "9181b56c2a21ab1d5e73cffe04fc762426d30aa7fac3c91141dd033f49a7fc8b",
                ):
                    with self.subTest(workflow=workflow, job=job, image=image):
                        mutated = deepcopy(fixed)
                        mutated[workflow]["jobs"][job]["container"]["image"] = image
                        with self.assertRaises(AssertionError):
                            self.assert_bookworm_image(mutated, workflow, job)
                with self.subTest(workflow=workflow, job=job, missing=True):
                    mutated = deepcopy(fixed)
                    del mutated[workflow]["jobs"][job]["container"]
                    with self.assertRaises(AssertionError):
                        self.assert_bookworm_image(mutated, workflow, job)
        for workflow, job, prefix in CACHE_JOBS:
            for missing in ("Cargo.lock", "rust-toolchain.toml"):
                with self.subTest(workflow=workflow, job=job, missing=missing):
                    mutated = deepcopy(fixed)
                    step = next(step for step in mutated[workflow]["jobs"][job]["steps"]
                                if str(step.get("uses", "")).startswith("actions/cache/restore@"))
                    remaining = "rust-toolchain.toml" if missing == "Cargo.lock" else "Cargo.lock"
                    step["with"]["key"] = ("${{ runner.os }}-" + prefix +
                                           "-${{ hashFiles('" + remaining + "') }}")
                    with self.assertRaises(AssertionError):
                        self.assert_compiler_cache(mutated, workflow, job, prefix)
            for field, value in (("path", "target\n"),
                                 ("restore-keys", "wrong-prefix\n")):
                with self.subTest(workflow=workflow, job=job, field=field):
                    mutated = deepcopy(fixed)
                    step = next(step for step in mutated[workflow]["jobs"][job]["steps"]
                                if str(step.get("uses", "")).startswith("actions/cache/restore@"))
                    step["with"][field] = value
                    with self.assertRaises(AssertionError):
                        self.assert_compiler_cache(mutated, workflow, job, prefix)

    def test_merge_queue_reports_required_checks_without_pr_metadata(self):
        for name in ("check.yml", "supply-chain.yml"):
            workflow = self.workflows[name]
            self.assertEqual(workflow["on"]["merge_group"], {"types": ["checks_requested"]})
            self.assertEqual(workflow["concurrency"]["cancel-in-progress"],
                             "${{ github.event_name == 'pull_request' }}")
        gates = self.workflows["supply-chain.yml"]["jobs"]
        self.assertEqual(gates["pr-lint"]["name"], "pr-lint")
        self.assertEqual(gates["gitleaks"]["name"], "gitleaks")
        self.assertEqual(gates["gitleaks"]["if"], "${{ !cancelled() }}")
        steps = gates["pr-lint"]["steps"]
        for name in ("Resolve PR title/body", "Check title, body, branch and commits"):
            step = next(s for s in steps if s.get("name") == name)
            self.assertEqual(step["if"], "github.event_name != 'merge_group'")
        receipt = next(s for s in steps if s.get("name") == "Accept metadata already linted on the PR")
        self.assertEqual(receipt["if"], "github.event_name == 'merge_group'")
        self.assertIn("echo ", receipt["run"])
        self.assertEqual(self.workflows["check.yml"]["jobs"]["ci-ok"]["name"], "ci-ok")
        # Queue validation never becomes a deployment entry point.
        for name in ("deploy-staging.yml", "deploy-production.yml"):
            self.assertNotIn("merge_group", self.workflows[name]["on"])

    def test_gitleaks_dispatch_uses_trusted_main_policy(self):
        steps = self.workflows["supply-chain.yml"]["jobs"]["gitleaks"]["steps"]
        checkout = next(s for s in steps if str(s.get("uses", "")).startswith("actions/checkout@"))
        self.assertEqual(checkout["with"]["fetch-depth"], "0")
        self.assertEqual(checkout["with"]["persist-credentials"], "false")
        scan = next(s for s in steps if s.get("name") == "Scan the full history")
        self.assertEqual(scan["env"]["EVENT_NAME"],
                         "${{ github.event.pull_request.number && 'pull_request' || github.event_name }}")
        self.assertEqual(scan["env"]["BASE_REF"],
                         "${{ github.event.pull_request.base.ref || github.event.merge_group.base_ref || "
                         "(github.event_name == 'workflow_dispatch' && 'refs/heads/main') }}")
        self.assertEqual(scan["run"], "bash .github/scripts/gitleaks-scan.sh")
        selftest = next(s for s in steps if s.get("name") == "Self-test the PR scan policy")
        self.assertEqual(selftest["run"], "bash .github/scripts/test-gitleaks-scan.sh")
        self.assertLess(steps.index(selftest), steps.index(scan))

    def test_pr_lint_feeds_changed_files_to_the_t0_gate(self):
        # The T0 attestation floor in pr_standards.py needs the PR file list.
        # Pin the step and its wiring so the gate cannot be silently starved.
        # The step runs on PR events only: on push there is no PR number and
        # the numeric guard would fail every main commit.
        steps = self.workflows["supply-chain.yml"]["jobs"]["pr-lint"]["steps"]
        listed = next(s for s in steps if s.get("name") == "List changed files")
        self.assertEqual(listed["if"],
                         "github.event.pull_request.number || github.event_name == 'workflow_dispatch'")
        self.assertIn("pulls/", listed["run"])
        self.assertIn("previous_filename", listed["run"])
        self.assertEqual(listed["shell"], "python3 -I {0}")
        self.assertEqual(listed["env"]["EVENT_HEAD_SHA"], "${{ github.event.pull_request.head.sha }}")
        self.assertEqual(listed["env"]["EVENT_BASE_SHA"], "${{ github.event.pull_request.base.sha }}")
        self.assertIn('"--paginate", "--slurp"', listed["run"])
        self.assertIn('len(entries) != count', listed["run"])
        self.assertLess(listed["run"].index('len(entries) != count'),
                        listed["run"].index('entry.get("previous_filename")'))
        self.assertIn('"--ignore-submodules=none"', listed["run"])
        self.assertIn('"--no-renames", "-z", merge_base, head', listed["run"])
        self.assertIn('"merge-base", base, head', listed["run"])
        self.assertIn('f"repos/{repo}/git/ref/heads/main"', listed["run"])
        self.assertLess(listed["run"].index('base = main["object"]["sha"]'),
                        listed["run"].index('"merge-base", base, head'))
        self.assertIn('identity(snapshot()) != identity(pr)', listed["run"])
        history = next(s for s in steps if s.get("name") == "Check out complete dispatch history")
        self.assertEqual(history["if"], "github.event_name == 'workflow_dispatch'")
        self.assertTrue(history["uses"].startswith("actions/checkout@"))
        self.assertEqual(history["with"]["ref"], "${{ github.sha }}")
        self.assertEqual(history["with"]["path"], "pr-diff")
        self.assertEqual(history["with"]["fetch-depth"], "0")
        self.assertEqual(history["with"]["persist-credentials"], "false")
        self.assertLess(steps.index(history), steps.index(listed))
        check = next(s for s in steps if s.get("name") == "Check title, body, branch and commits")
        self.assertEqual(check["env"]["CHANGED_FILES_FILE"],
                         "${{ steps.changed.outputs.changed_files_file }}")
        self.assertIn("CHANGED_FILES", check["run"])

    def test_pr_lint_runs_the_gate_from_the_base_branch(self):
        # The working tree is the PR merge ref: importing pr_standards.py from
        # it would let a PR weaken its own T0 floor and pass itself. The gate
        # must come from the base branch (same shape as the gitleaks
        # base-branch policy) and fail closed when that copy is missing.
        steps = self.workflows["supply-chain.yml"]["jobs"]["pr-lint"]["steps"]
        base = next(s for s in steps if s.get("name") == "Check out base-branch gate")
        self.assertEqual(base["if"],
                         "github.event.pull_request.number || github.event_name == 'workflow_dispatch'")
        self.assertTrue(str(base.get("uses", "")).startswith("actions/checkout@"))
        self.assertEqual(base["with"]["ref"],
                         "${{ github.event.pull_request.base.sha || 'main' }}")
        verify = next(s for s in steps if s.get("name") == "Verify base-branch gate snapshot")
        self.assertEqual(verify["if"], base["if"])
        self.assertEqual(verify["env"]["EXPECTED_BASE_SHA"], "${{ steps.changed.outputs.base_sha }}")
        self.assertEqual(verify["shell"], "python3 -I {0}")
        self.assertIn('if actual != expected:', verify["run"])
        self.assertLess(steps.index(base), steps.index(verify))
        self.assertEqual(base["with"]["path"], "base-gate")
        self.assertEqual(base["with"]["sparse-checkout"], ".github/scripts")
        self.assertEqual(base["with"]["persist-credentials"], "false")
        check = next(s for s in steps if s.get("name") == "Check title, body, branch and commits")
        self.assertLess(steps.index(base), steps.index(check))
        self.assertLess(steps.index(verify), steps.index(check))
        self.assertIn("base-gate", check["run"])
        self.assertIn("Base-branch gate checkout is missing", check["run"])

    def test_pr_lint_runs_no_pr_controlled_code_before_the_gate(self):
        # The unit-test and squash-parse steps execute the PR head's own files
        # (test_pr_standards.py imports the head's pr_standards.py;
        # commit-parse-guard.cjs runs from the head checkout). They must run
        # only after the base-branch gate has consumed its inputs: an earlier
        # slot runs after Resolve writes the body to the predictable
        # $RUNNER_TEMP/pr-body.md, so a PR could rewrite that file (or poison
        # $GITHUB_PATH/$GITHUB_ENV) and have the trusted gate validate
        # substituted input.
        steps = self.workflows["supply-chain.yml"]["jobs"]["pr-lint"]["steps"]
        names = [s.get("name") for s in steps]
        check = names.index("Check title, body, branch and commits")
        for name in ("Unit-test the lint",
                     "Check the squash commit parses for release notes"):
            self.assertLess(check, names.index(name),
                            f"{name} must run after the gate has consumed its inputs")

    def test_quality_gates_diff_merge_checkout_against_its_first_parent(self):
        steps = self.workflows["check.yml"]["jobs"]["check"]["steps"]
        expected_base = "${{ github.event.merge_group.base_sha || (github.event.pull_request && format('{0}^1', github.sha)) || github.event.before || 'origin/main' }}"
        expected_head = "${{ github.sha }}"
        for name in (
            "Floor guard (HARD, CONSTRAINTS.md floor)",
            "Unwrap in request paths (HARD)",
            "Semgrep Rust rules (HARD)",
        ):
            with self.subTest(name=name):
                step = next(step for step in steps if step.get("name") == name)
                base_key = "FLOOR_BASE" if name.startswith("Floor guard") else "QUALITY_BASE"
                head_key = "FLOOR_HEAD" if name.startswith("Floor guard") else "QUALITY_HEAD"
                self.assertEqual(step["env"][base_key], expected_base)
                self.assertEqual(step["env"][head_key], expected_head)

    def test_python_intake_ratchet_runs_in_check_against_the_checked_out_base(self):
        steps = self.workflows["check.yml"]["jobs"]["check"]["steps"]
        [step] = [step for step in steps if step.get("name") == "Ratchet Python script intake (HARD)"]
        expected = "${{ github.event.merge_group.base_sha || (github.event.pull_request && format('{0}^1', github.sha)) || github.event.before }}"
        self.assertEqual(step["env"]["INTAKE_BASE"], expected)
        self.assertEqual(step["run"], 'python3 scripts/ci/check-python-intake.py --hard "$INTAKE_BASE"')
        self.assertEqual(step["if"], "github.event_name == 'pull_request' || github.event_name == 'merge_group' || github.event_name == 'push'")
        self.assertNotIn("continue-on-error", step)

    def test_rust_tests_timeout_leaves_headroom_for_the_suite(self):
        # Suite-only since the HARD patch-coverage measurement split out of
        # this lane: the combined job outgrew 60 minutes (59m54s on main, one
        # 60m07s mid-measurement kill), while the replay alone measured ~30
        # min of a 42m16s job. 45 minutes keeps comfortable headroom for a
        # cache-cold or slow runner without letting a hung suite burn an hour.
        job = self.workflows["check.yml"]["jobs"]["rust-tests"]
        # BaseLoader keeps scalars as strings; "45" is the 45-minute limit.
        self.assertEqual(job["timeout-minutes"], "45")
        # The measurement lives in the sharded coverage jobs now: no step here
        # may re-merge it into this lane.
        names = [step.get("name") for step in job["steps"]]
        self.assertNotIn("Patch coverage (HARD, 80% of added lines)", names)

    def test_coverage_shard_and_merge_timeouts_cover_their_work(self):
        # The old single coverage job needed a 60-minute ceiling: the llvm-cov
        # replay alone measured ~30 min of a 42m16s job, with one 60m07s
        # mid-measurement kill. Shards carry a subset of the legs plus one
        # instrumented build, so 55 minutes keeps headroom for a cache-cold or
        # slow runner; the merge only downloads, unions and gates, so 15 is
        # plenty. A slow runner reports a coverage verdict, not a job timeout.
        jobs = self.workflows["check.yml"]["jobs"]
        # BaseLoader keeps scalars as strings.
        self.assertEqual(jobs["coverage-shard"]["timeout-minutes"], "55")
        self.assertEqual(jobs["patch-coverage"]["timeout-minutes"], "15")

    def test_rust_lane_cargo_cache_entries_are_pinned(self):
        # The `check` entry is written by `ignored-db-stores` and restored by the
        # ignored-db lanes, which rebuild the same non-instrumented graph. The
        # coverage shards build a unique instrumented graph under
        # `target/llvm-cov-target` that no other lane produces: restore-only
        # would cold-build the instrumented dependencies on every run after a
        # cache rotation. Every sweep shard builds the same whole-workspace
        # graph and restores `coverage-shard-0`, written only by the shard
        # with non-ignored partition 0; dedicated-leg shards own their
        # `coverage-shard-N` entry. Two writers must never share one entry (no
        # concurrent save race on `check`).
        jobs = self.workflows["check.yml"]["jobs"]
        # (shared-key, save-if); BaseLoader keeps scalars as strings.
        expected = {
            "check": ("lint", "${{ github.event_name == 'push' }}"),
            "rust-tests": ("check", "false"),
            "coverage-shard": (
                "${{ contains(matrix.legs, 'sweep-') && 'coverage-shard-0' "
                "|| format('coverage-shard-{0}', matrix.shard_index) }}",
                "${{ (github.event_name == 'push' || github.event_name == 'schedule') "
                "&& (!contains(matrix.legs, 'sweep-') "
                "|| contains(format(' {0} ', matrix.legs), ' sweep-nonignored:0/')) }}"),
            "ignored-db-stores": ("check", "${{ github.event_name == 'push' }}"),
            "ignored-db-runtime": ("check", "false"),
        }
        writers = []
        for job_id, (shared_key, save_if) in expected.items():
            cache = next(
                (step for step in jobs[job_id]["steps"]
                 if step.get("name") == "Restore cargo cache"),
                None,
            )
            with self.subTest(job=job_id):
                self.assertIsNotNone(cache, "Restore cargo cache step is missing")
                self.assertEqual(cache["with"]["shared-key"], shared_key)
                self.assertEqual(cache["with"]["save-if"], save_if)
            if save_if != "false":
                writers.append((job_id, shared_key))
                # A push-only writer must itself run on pushes.
                condition = jobs[job_id].get("if", "")
                if job_id == "check":
                    condition = condition.replace(
                        "(github.event_name != 'pull_request' || needs.job-inputs.outputs.pr-gate == 'success')", "")
                self.assertNotIn("github.event_name", condition, job_id)
                self.assertIn("github.event_name == 'pull_request'", jobs[job_id]["runs-on"], job_id)
        seen = set()
        for job_id, shared_key in writers:
            self.assertNotIn(
                shared_key, seen,
                f"{job_id} races another writer on shared-key {shared_key}")
            seen.add(shared_key)

    def test_rust_test_container_pins_disposable_database_service_address(self):
        job = self.workflows["check.yml"]["jobs"]["rust-tests"]
        prerequisites = next(
            step for step in job["steps"]
            if step.get("name") == "Job-container prerequisites (loopback forward to agent-testdb)"
        )
        self.assertEqual(prerequisites.get("shell"), "bash")
        self.assert_loopback_forward_is_pinned(prerequisites["run"])

    def test_coverage_shard_container_pins_disposable_database_service_address(self):
        # Same hardening as rust-tests: the coverage legs run long database
        # suites, and a main run lost service-alias DNS mid-suite. The block
        # stays byte-identical to the rust-tests copy: shared setup, not a
        # forked copy that can drift.
        jobs = self.workflows["check.yml"]["jobs"]
        runs = {}
        for job_id in ("rust-tests", "coverage-shard"):
            prerequisites = next(
                step for step in jobs[job_id]["steps"]
                if step.get("name") == "Job-container prerequisites (loopback forward to agent-testdb)"
            )
            self.assertEqual(prerequisites.get("shell"), "bash")
            runs[job_id] = prerequisites["run"]
        self.assert_loopback_forward_is_pinned(runs["coverage-shard"])
        self.assertEqual(runs["rust-tests"], runs["coverage-shard"],
                         "the lanes' loopback-forward blocks drifted apart")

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

    def test_rust_test_postgres_wal_budget_is_bounded(self):
        job = self.workflows["check.yml"]["jobs"]["rust-tests"]
        prepare = next(
            step for step in job["steps"]
            if step.get("name") == "Prepare isolated test databases"
        )
        verify = next(
            step for step in job["steps"]
            if step.get("name") == "Verify disposable Postgres defaults"
        )
        # The coverage replay exhausted 1 GiB even with the old 512 MB soft
        # WAL target. Keep a smaller target without changing durability or
        # the fixture's memory ceiling.
        self.assertIn("ALTER SYSTEM SET max_wal_size = '128MB'", prepare["run"])
        self.assertIn("ALTER SYSTEM SET min_wal_size = '32MB'", prepare["run"])
        self.assertIn("pg_reload_conf()", prepare["run"])
        self.assert_wal_reload_ordering_is_pinned(prepare["run"], "128MB", "32MB")
        self.assertIn("'max_wal_size': '128MB'", verify["run"])
        self.assertIn("'min_wal_size': '32MB'", verify["run"])

    def test_tmpfs_postgres_wal_budget_is_bounded_in_every_lane(self):
        # Run 39209332791: only rust-tests bounded WAL while the ignored lanes
        # ran the PG18 default (max_wal_size 1GB) on the same 1 GiB tmpfs, and
        # the stores lane PANICed with ENOSPC mid-suite. Every lane that mounts
        # the bounded service must carry its own budget and verify it.
        # rust-tests and coverage-shard are tighter because the coverage replay
        # exhausted 1 GiB at 512 MB (run 39360867142); rust-tests keeps the
        # budget the replay needed when it ran there. The other lanes stay at
        # 512/64 MB.
        budgets = {
            "rust-tests": ("128MB", "32MB"),
            "coverage-shard": ("128MB", "32MB"),
            "ignored-db-stores": ("512MB", "64MB"),
            "ignored-db-runtime": ("512MB", "64MB"),
        }
        for job_id, (max_wal, min_wal) in budgets.items():
            with self.subTest(job=job_id):
                job = self.workflows["check.yml"]["jobs"][job_id]
                prepare = next(
                    step for step in job["steps"]
                    if step.get("name") == "Prepare isolated test databases"
                )
                verify = next(
                    step for step in job["steps"]
                    if step.get("name") == "Verify disposable Postgres defaults"
                )
                self.assertIn(
                    f"ALTER SYSTEM SET max_wal_size = '{max_wal}'", prepare["run"]
                )
                self.assertIn(
                    f"ALTER SYSTEM SET min_wal_size = '{min_wal}'", prepare["run"]
                )
                self.assertIn("pg_reload_conf()", prepare["run"])
                # Reload-before-ALTER writes auto.conf but never applies it;
                # the verify probe would then fail online, so pin the order.
                run = prepare["run"]
                self.assertLess(
                    run.index("ALTER SYSTEM SET max_wal_size"),
                    run.index("pg_reload_conf()"),
                )
                self.assertLess(
                    run.index("ALTER SYSTEM SET min_wal_size"),
                    run.index("pg_reload_conf()"),
                )
                self.assertIn(f"'max_wal_size': '{max_wal}'", verify["run"])
                self.assertIn(f"'min_wal_size': '{min_wal}'", verify["run"])

    def test_nextest_lane_bounds_tmpfs_wal_and_reports_headroom(self):
        lane = self.workflows["reusable-rust-nextest.yml"]["jobs"]["nextest"]
        steps = lane["steps"]
        names = [step.get("name") for step in steps]
        prepare = next(
            step for step in steps
            if step.get("name") == "Prepare isolated test databases"
        )
        self.assertIn("ALTER SYSTEM SET max_wal_size = '512MB'", prepare["run"])
        self.assertIn("ALTER SYSTEM SET min_wal_size = '64MB'", prepare["run"])
        self.assertIn("pg_reload_conf()", prepare["run"])
        run = prepare["run"]
        self.assertLess(
            run.index("ALTER SYSTEM SET max_wal_size"),
            run.index("pg_reload_conf()"),
        )
        self.assertLess(
            run.index("ALTER SYSTEM SET min_wal_size"),
            run.index("pg_reload_conf()"),
        )
        # The nextest lane must verify the effective settings before tests run:
        # pg_reload_conf() returning false still exits 0 under ON_ERROR_STOP,
        # and the report only prints pg_settings. Without this probe the lane
        # can run its whole suite on the PG18 default 1GB WAL budget.
        self.assertIn("Verify disposable Postgres defaults", names)
        self.assertEqual(
            names.index("Verify disposable Postgres defaults"),
            names.index("Prepare isolated test databases") + 1,
        )
        verify = next(
            step for step in steps
            if step.get("name") == "Verify disposable Postgres defaults"
        )
        self.assertEqual(verify.get("shell"), "bash")
        for key, value in (
            ("data_directory", "/var/lib/postgresql/18/docker"),
            ("fsync", "on"),
            ("full_page_writes", "on"),
            ("synchronous_commit", "on"),
            ("max_wal_size", "512MB"),
            ("min_wal_size", "64MB"),
        ):
            self.assertIn(f"'{key}': '{value}'", verify["run"])
        self.assertIn("current_setting(", verify["run"])
        # Pin the rejection itself, not just the expected values: deleting the
        # comparison makes the step print whatever it fetches and exit 0.
        self.assertIn("if settings != expected:", verify["run"])
        self.assertIn(
            "raise SystemExit('disposable Postgres data path or durability defaults changed')",
            verify["run"],
        )
        self.assertIn("Report Postgres storage headroom", names)
        report = next(
            step for step in steps
            if step.get("name") == "Report Postgres storage headroom"
        )
        self.assertEqual(
            names.index("Report Postgres storage headroom"),
            names.index("Verify disposable Postgres defaults") + 1,
        )
        self.assertIn("ON_ERROR_STOP=1", report["run"])
        self.assertIn("pg_database_size", report["run"])
        self.assertIn("pg_ls_waldir()", report["run"])
        # Post-suite bracket: max_wal_size is a soft target, so the pre-suite
        # report cannot show peak WAL. The post-suite report always runs after
        # the suite for the next ENOSPC triage.
        self.assertIn("Report Postgres storage headroom (post-suite)", names)
        post = next(
            step for step in steps
            if step.get("name") == "Report Postgres storage headroom (post-suite)"
        )
        self.assertEqual(post.get("if"), "always()")
        self.assertGreater(
            names.index("Report Postgres storage headroom (post-suite)"),
            names.index("cargo nextest (unit and binary, retries=1, JUnit)"),
        )
        self.assertIn("ON_ERROR_STOP=1", post["run"])
        self.assertIn("pg_database_size", post["run"])
        self.assertIn("pg_ls_waldir()", post["run"])

    def test_every_rust_lane_guards_runner_disk_headroom(self):
        lanes = [
            (workflow, job_id)
            for workflow, job_id in (
                ("check.yml", "check"),
                ("check.yml", "rust-tests"),
                ("check.yml", "coverage-shard"),
                ("check.yml", "ignored-db-stores"),
                ("check.yml", "ignored-db-runtime"),
                ("reusable-rust-nextest.yml", "nextest"),
            )
        ]
        self.assertEqual(len(lanes), 6)
        guards = []
        for workflow, job_id in lanes:
            with self.subTest(workflow=workflow, job=job_id):
                steps = self.workflows[workflow]["jobs"][job_id]["steps"]
                names = [step.get("name") for step in steps]
                prereq = next(
                    name for name in names
                    if str(name).startswith("Job-container prerequisites")
                )
                self.assertIn("Guard runner disk headroom", names)
                self.assertEqual(
                    names.index("Guard runner disk headroom"),
                    names.index(prereq) + 1,
                )
                guard = next(
                    step for step in steps
                    if step.get("name") == "Guard runner disk headroom"
                )
                self.assertEqual(guard.get("shell"), "bash")
                run = guard["run"]
                self.assertIn("floor=1073741824", run)
                self.assertIn("::error::runner disk exhausted", run)
                self.assertIn("Infra flake: rerun the job.", run)
                # Pin the rejection path, not just the floor literal: a guard
                # that keeps the floor and error text but stops comparing
                # free_bytes must fail offline.
                self.assertIn('for mount in / "$GITHUB_WORKSPACE"', run)
                self.assertIn("df -B1 --output=avail", run)
                self.assertIn('if [ "$free_bytes" -lt "$floor" ]', run)
                self.assertIn("exit 1", run)
                guards.append((workflow, job_id, run))
        # All six copies stay byte-identical: a single-copy exit-1 removal or
        # -lt/-gt inversion must fail offline instead of silently disabling
        # the only fail-fast protection for that lane.
        bodies = [run for _, _, run in guards]
        self.assertEqual(len(set(bodies)), 1, "the lanes' disk guards drifted apart")
        # Execute each guard with a stubbed df: fail when either mount is below
        # the floor, pass when both are at or above it. Follows the stub
        # pattern in scripts/test_ci_postgres_storage.py.
        floor = 1073741824
        scenarios = (
            ("root low", floor - 1, floor, 1),
            ("workspace low", floor, floor - 1, 1),
            ("both low", floor - 1, floor - 1, 1),
            ("both at floor", floor, floor, 0),
            ("both above", floor + 1, floor + 1, 0),
        )
        stubs = (
            'df() { if [ "$1" = "-h" ]; then return 0; fi; '
            'last="${@: -1}"; '
            'if [ "$last" = "/" ]; then printf \'Avail\\n%s\\n\' "$STUB_ROOT_AVAIL"; '
            'else printf \'Avail\\n%s\\n\' "$STUB_WS_AVAIL"; fi; }; '
            "du() { return 0; }; "
        )
        with tempfile.TemporaryDirectory() as tmp:
            workspace = os.path.join(tmp, "ws")
            runner_temp = os.path.join(tmp, "rt")
            os.makedirs(workspace)
            os.makedirs(runner_temp)
            for workflow, job_id, run in guards:
                for label, root_avail, ws_avail, expected in scenarios:
                    with self.subTest(workflow=workflow, job=job_id, case=label):
                        env = dict(
                            os.environ,
                            GITHUB_WORKSPACE=workspace,
                            RUNNER_TEMP=runner_temp,
                            STUB_ROOT_AVAIL=str(root_avail),
                            STUB_WS_AVAIL=str(ws_avail),
                        )
                        result = subprocess.run(
                            ["bash", "-c", stubs + run],
                            env=env,
                            capture_output=True,
                            text=True,
                            check=False,
                        )
                        self.assertEqual(
                            result.returncode, expected,
                            f"{label}: root={root_avail} ws={ws_avail} "
                            f"stdout={result.stdout!r} stderr={result.stderr!r}",
                        )

    def test_postgres_lanes_report_storage_headroom_post_suite(self):
        # max_wal_size is a soft checkpoint target, not a hard ceiling: the
        # pre-suite report cannot show peak WAL. Every Postgres lane brackets
        # its run with an always-runs post-suite report for ENOSPC triage.
        for job_id in ("rust-tests", "coverage-shard", "ignored-db-stores", "ignored-db-runtime"):
            with self.subTest(job=job_id):
                job = self.workflows["check.yml"]["jobs"][job_id]
                steps = job["steps"]
                names = [step.get("name") for step in steps]
                self.assertIn("Report Postgres storage headroom (post-suite)", names)
                post = next(
                    step for step in steps
                    if step.get("name") == "Report Postgres storage headroom (post-suite)"
                )
                self.assertEqual(post.get("if"), "always()")
                # coverage-shard runs no plain `cargo test` step: its suite is
                # the llvm-cov legs inside the Patch coverage legs step.
                test_steps = [
                    index for index, candidate in enumerate(steps)
                    if "cargo test" in str(candidate.get("run", ""))
                    or "Patch coverage" in str(candidate.get("name", ""))
                ]
                self.assertTrue(test_steps)
                self.assertGreater(steps.index(post), max(test_steps))
                self.assertIn("ON_ERROR_STOP=1", post["run"])
                self.assertIn("pg_database_size", post["run"])
                self.assertIn("pg_ls_waldir()", post["run"])
                self.assertIn("max_wal_size", post["run"])
                self.assertIn("min_wal_size", post["run"])

    def test_stores_container_pins_disposable_database_service_address(self):
        # Same hardening as rust-tests: the stores lane runs ~30 sequential
        # database suites, and a main run lost service-alias DNS mid-suite
        # (EAI_AGAIN on agent-testdb while Postgres PANIC-recovered on ENOSPC).
        job = self.workflows["check.yml"]["jobs"]["ignored-db-stores"]
        prerequisites = next(
            step for step in job["steps"]
            if step.get("name") == "Job-container prerequisites (loopback forward to agent-testdb)"
        )
        self.assertEqual(prerequisites.get("shell"), "bash")
        run = prerequisites["run"]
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

    def test_stores_postgres_wal_budget_is_bounded(self):
        # Keep the broader stores-lane budget from main; the smaller target is
        # specific to the longer rust-tests coverage replay.
        job = self.workflows["check.yml"]["jobs"]["ignored-db-stores"]
        prepare = next(
            step for step in job["steps"]
            if step.get("name") == "Prepare isolated test databases"
        )
        verify = next(
            step for step in job["steps"]
            if step.get("name") == "Verify disposable Postgres defaults"
        )
        self.assertIn("ALTER SYSTEM SET max_wal_size = '512MB'", prepare["run"])
        self.assertIn("ALTER SYSTEM SET min_wal_size = '64MB'", prepare["run"])
        self.assertIn("pg_reload_conf()", prepare["run"])
        self.assert_wal_reload_ordering_is_pinned(prepare["run"])
        self.assertIn("'max_wal_size': '512MB'", verify["run"])
        self.assertIn("'min_wal_size': '64MB'", verify["run"])

    def test_runtime_container_pins_disposable_database_service_address(self):
        # Same hardening as rust-tests and the stores lane: the runtime lane
        # runs 26 sequential database suites, and a long run must not depend
        # on service-alias DNS staying up (EAI_AGAIN on agent-testdb hit a
        # stores run while Postgres PANIC-recovered on ENOSPC).
        # The runtime WAL cap lives in this lane too (see
        # test_runtime_postgres_wal_budget_is_bounded below).
        job = self.workflows["check.yml"]["jobs"]["ignored-db-runtime"]
        prerequisites = next(
            step for step in job["steps"]
            if step.get("name") == "Job-container prerequisites (loopback forward to agent-testdb)"
        )
        self.assertEqual(prerequisites.get("shell"), "bash")
        run = prerequisites["run"]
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

    def test_lfg_router_db_regressions_route_through_the_ignored_coverage_sweep(self):
        jobs = self.workflows["check.yml"]["jobs"]
        stores_steps = jobs["ignored-db-stores"]["steps"]
        store_commands = "\n".join(step.get("run", "") for step in stores_steps)
        self.assertNotRegex(
            store_commands,
            r"--test[=\s]+(?:lfg_interactions|lfg_nonce_malformed_history_acceptance)\b",
        )
        self.assertIn(
            "cargo test -p two-bot-core --features db --locked lfg_store::"
            " -- --ignored --test-threads=1",
            store_commands,
        )

        coverage = jobs["coverage-shard"]
        service = coverage["services"]["agent-testdb"]
        self.assertEqual(service["env"]["POSTGRES_USER"], "agent_test")
        self.assertEqual(service["env"]["POSTGRES_DB"], "agent_test")
        self.assertEqual(service["env"]["POSTGRES_HOST_AUTH_METHOD"], "trust")
        self.assertFalse(service.get("ports"))
        # Both binaries use the job-private loopback when this alias is set.
        self.assertEqual(coverage["env"]["TWO_LFG_TESTDB_CI"], "1")
        steps = coverage["steps"]
        forward = next(
            index for index, step in enumerate(steps)
            if "TCP-LISTEN:5432,bind=127.0.0.1,reuseaddr,fork TCP:agent-testdb:5432"
            in step.get("run", "")
        )
        prepare = next(index for index, step in enumerate(steps)
                       if step.get("id") == "prepare_test_databases")
        legs = next(index for index, step in enumerate(steps) if step.get("id") == "legs")
        self.assertLess(forward, prepare)
        self.assertLess(prepare, legs)
        self.assertIn("createdb -h agent-testdb -U agent_test two_bot_test_ci",
                      steps[prepare]["run"])
        # Durable Select and preview cases instead read the guarded bootstrap URL.
        self.assertEqual(
            steps[legs]["env"]["TWO_TEST_DATABASE_URL"],
            "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci",
        )
        lines = shell_logical_lines(steps[legs]["run"])
        sweep = lines.index("if selected sweep-ignored; then")
        [command] = lines[sweep + 1:lines.index("fi", sweep)]
        self.assertTrue(command.startswith(
            'test_run "$COV" llvm-cov --workspace --lib --bins --tests '
            '--features two-bot-core/db --locked --no-fail-fast --no-report '
            '-- --ignored --test-threads=1'
        ), command)
        self.assertNotRegex(
            "\n".join(lines[:sweep]), r"\b(?:TWO_TEST_DATABASE_URL|TWO_LFG_TESTDB_CI)=",
        )

    def test_event_store_acceptance_runs_in_required_disposable_sweep(self):
        jobs = self.workflows["check.yml"]["jobs"]
        stores = jobs["ignored-db-stores"]
        coverage = jobs["coverage-shard"]
        targets = {f"event_store_s{slice_number}" for slice_number in range(1, 9)}
        for job in (stores, coverage):
            with self.subTest(job=job["name"]):
                for step in job["steps"]:
                    for target in targets:
                        self.assertNotRegex(step.get("run", ""), rf"--test\s+{target}\b")

        self.assertEqual(coverage["if"], stores["if"])
        self.assertEqual(jobs["coverage-plan"]["if"], coverage["if"])
        self.assertIn("coverage-plan", coverage["needs"])
        self.assertEqual(
            coverage["strategy"]["matrix"],
            "${{ fromJSON(inputs.coverage_archive_baseline && needs.coverage-plan.outputs.matrix"
            " || needs.coverage-plan.outputs.local-matrix) }}",
        )
        self.assertEqual(
            jobs["coverage-archive-shard"]["strategy"]["matrix"],
            "${{ fromJSON(needs.coverage-plan.outputs.archive-matrix) }}",
        )
        self.assertIn("coverage-shard", jobs["ci-ok"]["needs"])
        [aggregate] = [step for step in jobs["ci-ok"]["steps"] if step.get("id") == "aggregate"]
        self.assertEqual(aggregate["env"]["COVERAGE_SHARD_RESULT"], "${{ needs.coverage-shard.result }}")
        self.assertIn('("coverage-shard", "COVERAGE_SHARD_RESULT", "RUST_SELECTED")', aggregate["run"])

        [legs] = [step for step in coverage["steps"] if step.get("id") == "legs"]
        self.assertEqual(
            legs["env"]["TWO_TEST_DATABASE_URL"],
            "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci",
        )
        coverage_db = coverage["services"]["agent-testdb"]
        stores_db = stores["services"]["agent-testdb"]
        self.assertNotIn("ports", coverage_db)
        self.assertEqual(coverage_db["image"], stores_db["image"])
        for key in ("POSTGRES_USER", "POSTGRES_DB", "POSTGRES_HOST_AUTH_METHOD"):
            self.assertEqual(coverage_db["env"][key], stores_db["env"][key])
        steps_by_id = {step["id"]: step for step in coverage["steps"] if "id" in step}
        self.assertIn("createdb -h agent-testdb -U agent_test two_bot_test_ci",
                      steps_by_id["prepare_test_databases"]["run"])
        for step_id in ("prepare_test_databases", "verify_disposable_postgres"):
            self.assertIn(f"steps.{step_id}.outcome == 'success'", legs["if"])

        # The workspace graph enables Discord's DB feature through the bot.
        workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]
        self.assertTrue({"crates/discord", "crates/bot"}.issubset(workspace["members"]))
        bot = tomllib.loads((ROOT / "crates/bot/Cargo.toml").read_text())
        discord_dependency = bot["dependencies"]["two-bot-discord"]
        self.assertFalse(discord_dependency.get("optional", False))
        self.assertIn("db", discord_dependency["features"])
        discord = tomllib.loads((ROOT / "crates/discord/Cargo.toml").read_text())
        registered = {target["name"]: target["path"] for target in discord["test"]}
        [block] = re.findall(r"^if selected sweep-nonignored; then\n(.*?)\nfi$",
                             legs["run"], re.MULTILINE | re.DOTALL)
        [command] = shell_logical_lines(block.strip())
        cargo, _, libtest = command.partition(" -- ")
        self.assertEqual(shlex.split(cargo), [
            "test_run", "$COV", "llvm-cov", "--workspace", "--lib", "--bins", "--tests",
            "--features", "two-bot-core/db", "--locked", "--no-fail-fast", "--no-report",
        ])
        # Every argument after the separator belongs to a skip pair. A bare
        # libtest filter or --ignored could silently drop the acceptance tests.
        args = shlex.split(libtest)
        self.assertEqual(len(args) % 2, 0)
        self.assertTrue(all(arg == "--skip" for arg in args[::2]), args)
        for target in sorted(targets):
            with self.subTest(target=target):
                self.assertEqual(registered[target], f"tests/{target}.rs")
                source = (ROOT / "crates/discord" / registered[target]).read_text()
                tests = re.findall(r"(?m)^#\[(?:tokio::)?test(?:\([^\n]*\))?\]\n"
                                   r"(?:#\[[^\n]*\]\n)*(?:async )?fn (\w+)\(", source)
                self.assertTrue(tests)
                self.assertNotRegex(source, r"(?m)^#\[[^\n]*\bignore\b")
                self.assertIn('std::env::var("TWO_TEST_DATABASE_URL")', source)
                self.assertEqual(
                    [(name, skip) for name in tests for skip in args[1::2] if skip in name],
                    [],
                )

    def test_custom_command_db_targets_run_once_in_required_sweeps(self):
        jobs = self.workflows["check.yml"]["jobs"]
        stores = jobs["ignored-db-stores"]
        shards = [jobs["coverage-shard"], jobs["coverage-archive-shard"]]
        targets = {
            "two-bot-core": ("crates/core", ["custom_command_store", "automation_transfer"]),
            "two-bot-discord": ("crates/discord", [
                "custom_command_runtime", "custom_command_uncertain_delivery_acceptance"]),
        }
        names = [name for _, group in targets.values() for name in group]
        for job_id, job in self.workflows["check.yml"]["jobs"].items():
            for step in job.get("steps", []):
                for target in names:
                    with self.subTest(job=job_id, target=target):
                        self.assertNotRegex(step.get("run", ""), rf"--test\s+{target}\b")

        # Both coverage routes replay the same legs on the same disposable
        # service, with the CI opt-ins the fixtures need for the loopback host.
        stores_db = stores["services"]["agent-testdb"]
        for shard in shards:
            self.assertIn("coverage-plan", shard["needs"])
            self.assertEqual(shard["steps"], shards[0]["steps"])
            env = shard["env"] if "TWO_CUSTOM_COMMAND_TEST_CI" in shard.get("env", {}) \
                else shard["container"]["env"]
            for key in ("TWO_CUSTOM_COMMAND_TEST_CI", "TWO_AUTOMATION_TRANSFER_TEST_CI"):
                self.assertEqual(env[key], "1")
            db = shard["services"]["agent-testdb"]
            self.assertNotIn("ports", db)
            self.assertEqual(db["image"], stores_db["image"])
            for key in ("POSTGRES_USER", "POSTGRES_DB", "POSTGRES_HOST_AUTH_METHOD"):
                self.assertEqual(db["env"][key], stores_db["env"][key])
        self.assertIn("coverage-shard", jobs["ci-ok"]["needs"])

        # The non-ignored sweep runs the unignored tests and sweep-ignored runs
        # the rest; together they match the removed --include-ignored runs.
        [legs] = [step for step in shards[0]["steps"] if step.get("id") == "legs"]
        sweeps = {}
        for leg, mode in (("sweep-nonignored", []), ("sweep-ignored", ["--ignored", "--test-threads=1"])):
            [block] = re.findall(rf"^if selected {leg}; then\n(.*?)\nfi$",
                                 legs["run"], re.MULTILINE | re.DOTALL)
            [command] = shell_logical_lines(block.strip())
            cargo, _, libtest = command.partition(" -- ")
            self.assertEqual(shlex.split(cargo)[:6], [
                "test_run", "$COV", "llvm-cov", "--workspace", "--lib", "--bins"])
            self.assertIn("--tests", shlex.split(cargo))
            self.assertIn("two-bot-core/db", shlex.split(cargo))
            args = shlex.split(libtest)
            self.assertEqual(args[:len(mode)], mode)
            skips = args[len(mode):]
            self.assertEqual(len(skips) % 2, 0)
            self.assertTrue(all(arg == "--skip" for arg in skips[::2]), skips)
            sweeps[leg] = skips[1::2]

        # The bot enables the Discord DB feature, so the workspace sweep compiles
        # both cfg(feature = "db") Discord targets without a dedicated leg.
        bot = tomllib.loads((ROOT / "crates/bot/Cargo.toml").read_text())
        self.assertIn("db", bot["dependencies"]["two-bot-discord"]["features"])
        # Attributes may sit on either side of the test attribute.
        test_fn = (r"(?m)^((?:#\[[^\n]*\]\n)*#\[(?:tokio::)?test(?:\([^\n]*\))?\]\n"
                   r"(?:#\[[^\n]*\]\n)*)(?:async )?fn (\w+)\(")
        for crate_dir, group in targets.values():
            manifest = tomllib.loads((ROOT / crate_dir / "Cargo.toml").read_text())
            registered = {target["name"]: target["path"] for target in manifest["test"]}
            for target in group:
                with self.subTest(target=target):
                    self.assertEqual(registered[target], f"tests/{target}.rs")
                    source = (ROOT / crate_dir / registered[target]).read_text()
                    self.assertTrue(source.startswith('#![cfg(feature = "db")]'))
                    tests = re.findall(test_fn, source)
                    for path, module in re.findall(r'#\[path = "([^"]+)"\]\nmod (\w+);', source):
                        nested = (ROOT / crate_dir / "tests" / path).read_text()
                        tests += [(attrs, f"{module}::{name}")
                                  for attrs, name in re.findall(test_fn, nested)]
                    self.assertTrue(any("#[ignore" in attrs for attrs, _ in tests))
                    for attrs, name in tests:
                        leg = "sweep-ignored" if "#[ignore" in attrs else "sweep-nonignored"
                        self.assertEqual([skip for skip in sweeps[leg] if skip in name], [], name)

    def test_community_store_tests_and_clippy_use_required_lanes(self):
        jobs = self.workflows["check.yml"]["jobs"]
        self.assertNotIn("community-db", jobs)
        lint = next(step for step in jobs["check"]["steps"]
                    if step.get("name") == "channel moderation store clippy")
        self.assertEqual(lint["if"], "needs.job-inputs.outputs.rust != 'false'")
        self.assertEqual(shlex.split(lint["run"]), [
            "cargo", "clippy", "-p", "two-bot-core", "--features", "db",
            "--all-targets", "--locked", "--", "-D", "warnings",
        ])

        coverage = next(step for step in jobs["coverage-shard"]["steps"]
                        if step.get("id") == "legs")
        self.assertEqual(
            coverage["env"]["TWO_TEST_DATABASE_URL"],
            "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci",
        )
        self.assertIn("steps.verify_disposable_postgres.outcome == 'success'", coverage["if"])
        sweep = coverage["run"].split("if selected sweep-nonignored; then\n", 1)[1].split("\nfi", 1)[0]
        [sweep_command] = shell_logical_lines(sweep)
        command, filters = sweep_command.split(" -- ", 1)
        self.assertIn('test_run "$COV" llvm-cov --workspace --lib --bins --tests', command)
        self.assertIn("--features two-bot-core/db --locked --no-fail-fast", command)
        args = shlex.split(filters)
        self.assertNotIn("--ignored", args)
        skips = [
            args[index + 1] if arg == "--skip" else arg.removeprefix("--skip=")
            for index, arg in enumerate(args)
            if arg == "--skip" or arg.startswith("--skip=")
        ]

        stores = "\n".join(step.get("run", "") for step in jobs["ignored-db-stores"]["steps"])
        for suite in ("community_store", "presence_store", "game_activity_store", "inactivity_store"):
            source = (ROOT / f"crates/core/src/{suite}.rs").read_text(encoding="utf-8")
            ignored = {
                _match_fn_name(source, _skip_trivia(source, mark.start()))
                for mark in IGNORE_MARK.finditer(source)
            }
            self.assertNotIn(None, ignored, suite)
            for name in sorted(ignored):
                self.assertIn(f"--lib {suite}::tests::{name} -- --ignored", stores)

            marks = list(re.finditer(r"^[ \t]*#\[(?:(?:::)?tokio::)?test\b", source, re.MULTILINE))
            self.assertTrue(marks, f"no test attributes found in {suite}")
            for mark in marks:
                name = _match_fn_name(source, _skip_trivia(source, mark.start()))
                self.assertIsNotNone(name, f"unrecognized test declaration in {suite}")
                if name in ignored:
                    continue
                test_path = f"{suite}::tests::{name}"
                for skip in skips:
                    self.assertNotIn(skip, test_path, f"nonignored sweep excludes {test_path}")

    def test_raw_retention_acceptance_runs_only_in_required_disposable_sweep(self):
        jobs = self.workflows["check.yml"]["jobs"]
        stores = jobs["ignored-db-stores"]
        coverage = jobs["coverage-shard"]
        archive = jobs["coverage-archive-shard"]
        targets = {"retention_raw_expiry", "retention_raw_expiry_bounds",
                   "retention_guarded_purge_raw_expiry"}
        for job in (stores, coverage):
            for step in job["steps"]:
                for target in targets:
                    self.assertNotRegex(step.get("run", ""), rf"--test\s+{target}\b")

        # PRs run every sweep partition on coverage shards. Pushes move two
        # partitions to archive shards that share the same steps and services.
        self.assertEqual(coverage["if"], stores["if"])
        self.assertEqual(jobs["coverage-plan"]["if"], coverage["if"])
        self.assertEqual(
            coverage["strategy"]["matrix"],
            "${{ fromJSON(inputs.coverage_archive_baseline && needs.coverage-plan.outputs.matrix"
            " || needs.coverage-plan.outputs.local-matrix) }}",
        )
        self.assertEqual(archive["strategy"]["matrix"],
                         "${{ fromJSON(needs.coverage-plan.outputs.archive-matrix) }}")
        self.assertEqual(archive["steps"], coverage["steps"])
        self.assertEqual(archive["services"], coverage["services"])
        [aggregate] = [step for step in jobs["ci-ok"]["steps"] if step.get("id") == "aggregate"]
        for job_id, env in (("coverage-shard", "COVERAGE_SHARD_RESULT"),
                            ("coverage-archive-shard", "COVERAGE_ARCHIVE_SHARD_RESULT")):
            self.assertIn(job_id, jobs["ci-ok"]["needs"])
            self.assertEqual(aggregate["env"][env], f"${{{{ needs.{job_id}.result }}}}")
            self.assertIn(f'("{job_id}", "{env}", ', aggregate["run"])

        # The removed stores step used this exact disposable database.
        [legs] = [step for step in coverage["steps"] if step.get("id") == "legs"]
        self.assertEqual(legs["env"]["TWO_TEST_DATABASE_URL"],
                         "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci")
        self.assertEqual(coverage["services"]["agent-testdb"]["image"],
                         stores["services"]["agent-testdb"]["image"])
        steps_by_id = {step["id"]: step for step in coverage["steps"] if "id" in step}
        self.assertIn("createdb -h agent-testdb -U agent_test two_bot_test_ci",
                      steps_by_id["prepare_test_databases"]["run"])
        for step_id in ("prepare_test_databases", "verify_disposable_postgres"):
            self.assertIn(f"steps.{step_id}.outcome == 'success'", legs["if"])

        workspace = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]
        self.assertIn("crates/cutover", workspace["members"])
        manifest = tomllib.loads((ROOT / "crates/cutover/Cargo.toml").read_text())
        registered = {target["name"]: target["path"] for target in manifest["test"]}
        [block] = re.findall(r"^if selected sweep-nonignored; then\n(.*?)\nfi$",
                             legs["run"], re.MULTILINE | re.DOTALL)
        [command] = shell_logical_lines(block.strip())
        cargo, _, libtest = command.partition(" -- ")
        self.assertEqual(shlex.split(cargo), [
            "test_run", "$COV", "llvm-cov", "--workspace", "--lib", "--bins", "--tests",
            "--features", "two-bot-core/db", "--locked", "--no-fail-fast", "--no-report",
        ])
        # Only skip pairs follow the separator: a bare filter or --ignored
        # could silently drop these non-ignored acceptance tests.
        args = shlex.split(libtest)
        self.assertEqual(len(args) % 2, 0)
        self.assertTrue(all(arg == "--skip" for arg in args[::2]), args)
        for target in sorted(targets):
            with self.subTest(target=target):
                path = ROOT / "crates/cutover" / registered[target]
                source = path.read_text()
                tests = re.findall(r"(?m)^#\[(?:tokio::)?test(?:\([^\n]*\))?\]\n"
                                   r"(?:#\[[^\n]*\]\n)*(?:async )?fn (\w+)\(", source)
                self.assertTrue(tests)
                self.assertNotRegex(source, r"(?m)^#\[[^\n]*\bignore\b")
                self.assertEqual(
                    [(name, skip) for name in tests for skip in args[1::2] if skip in name], [])
                # The URL read panics when unset, so a pass proves Postgres ran.
                # Two targets read it in a `#[path]` support module.
                texts = [source] + [(path.parent / support).read_text() for support in
                                    re.findall(r'(?m)^#\[path = "([^"]+)"\]', source)]
                self.assertTrue(any(
                    re.search(r'std::env::var\("TWO_TEST_DATABASE_URL"\)\s*\.expect\(', text)
                    for text in texts
                ))

    def test_runtime_postgres_wal_budget_is_bounded(self):
        # Keep the broader runtime-lane budget from main; the smaller target is
        # specific to the longer rust-tests coverage replay.
        job = self.workflows["check.yml"]["jobs"]["ignored-db-runtime"]
        prepare = next(
            step for step in job["steps"]
            if step.get("name") == "Prepare isolated test databases"
        )
        verify = next(
            step for step in job["steps"]
            if step.get("name") == "Verify disposable Postgres defaults"
        )
        self.assertIn("ALTER SYSTEM SET max_wal_size = '512MB'", prepare["run"])
        self.assertIn("ALTER SYSTEM SET min_wal_size = '64MB'", prepare["run"])
        self.assertIn("pg_reload_conf()", prepare["run"])
        self.assert_wal_reload_ordering_is_pinned(prepare["run"])
        self.assertIn("'max_wal_size': '512MB'", verify["run"])
        self.assertIn("'min_wal_size': '64MB'", verify["run"])

    def test_ops_acceptance_env_is_isolated_from_parallel_sweeps(self):
        suite = "settings_jobs::tests::ops_overrides_acceptance_tests::"
        for job_name in ("rust-tests", "coverage-shard"):
            with self.subTest(job=job_name):
                steps = self.workflows["check.yml"]["jobs"][job_name]["steps"]
                runs = [
                    (step, line)
                    for step in steps
                    for line in shell_logical_lines(step.get("run", ""))
                ]
                broad = [
                    line for _, line in runs
                    if "--workspace --lib --bins" in line
                    and "--ignored" not in line and "property_" not in line
                ]
                self.assertEqual(len(broad), 1)
                self.assertIn(f"--skip {suite}", broad[0])
                isolated = [
                    (step, line) for step, line in runs
                    if suite in line and f"--skip {suite}" not in line
                ]
                self.assertEqual(len(isolated), 1)
                step, command = isolated[0]
                self.assertIn("--workspace --bin two-bot" if job_name == "coverage-shard" else "-p two-bot --bin two-bot", command)
                self.assertIn("--features two-bot-core/db", command)
                self.assertIn("--locked", command)
                self.assertIn("--test-threads=1", command)
                self.assertNotIn("--ignore-run-fail", command)
                self.assertNotIn("--ignored", command)
                self.assertEqual(
                    step["env"]["TWO_TEST_DATABASE_URL"],
                    "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci",
                )
                if job_name == "coverage-shard":
                    self.assertIn("--no-report", command)
                    self.assertEqual(
                        shlex.split(command),
                        shlex.split(
                            'test_run "$COV" llvm-cov --no-report --workspace --bin two-bot '
                            '--features two-bot-core/db --locked -- '
                            f'{suite} --test-threads=1 --skip regenerate_reference_docs'
                        ),
                    )
                    blocks = {leg: [line for line in shell_logical_lines(block)
                                    if line.startswith(("cov_run ", "test_run "))]
                              for leg in ("sweep-nonignored", "sweep-extras")
                              for [block] in [re.findall(rf"if selected {leg}; then\n(.*?)\nfi",
                                                         step["run"], re.DOTALL)]}
                    # The sweep shards never run it; the sweep-extras shard
                    # runs it alone, after one exact serial fixture.
                    self.assertEqual(blocks["sweep-nonignored"], [broad[0]])
                    self.assertIn(" --exact --ignored --test-threads=1", blocks["sweep-extras"][0])
                    self.assertEqual(blocks["sweep-extras"][1], command)
                    self.assertTrue(broad[0].startswith("test_run "), broad[0])
                    self.assertLess(
                        step["run"].index(command),
                        step["run"].index("export TWO_TEST_DATABASE_URL="),
                    )

    def test_coverage_ops_replay_is_selected_serial_and_fails_closed(self):
        step = next(
            step for step in self.workflows["check.yml"]["jobs"]["coverage-shard"]["steps"]
            if step.get("name") == "Patch coverage legs (shard instrumented run, no report)"
        )
        suite = "settings_jobs::tests::ops_overrides_acceptance_tests::"
        run = step["run"]
        wrapper = run[run.index("cov_run() {"):run.index("# Main sweep")]
        sweeps = run[run.index("if selected sweep-nonignored; then"):
                     run.index("if selected_any core-stream_live_store")]
        bootstrap = "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci"
        # (legs, fail_ops, fail_sweep, invocations): the non-ignored sweep and
        # the sweep-extras shard's serial re-runs are separate blocks.
        cases = (
            ("", False, False, 0),
            ("sweep-ignored", False, False, 1),
            ("core-stream_live_store", False, False, 0),
            ("sweep-nonignored", False, False, 1),
            ("sweep-nonignored sweep-ignored", False, False, 2),
            ("sweep-extras", False, False, 6),
            ("sweep-extras store-invite_uses_saturation_acceptance", False, False, 5),
            ("sweep-extras", True, False, 6),
            ("sweep-nonignored", True, False, 1),
            ("sweep-nonignored", False, True, 1),
            ("sweep-nonignored sweep-ignored", False, True, 2),
            ("sweep-extras", False, True, 6),
        )
        with tempfile.TemporaryDirectory() as directory:
            stub = Path(directory) / "cargo-llvm-cov"
            stub.write_text(
                '#!/bin/bash\nprintf "%s\\t%s\\n" "$TWO_TEST_DATABASE_URL" "$*"\n'
                f'if [ "$FAIL_OPS" = 1 ] && [[ " $* " == *" -- {suite} "* ]]; '
                'then exit 23; fi\n'
                'if [ "$FAIL_SWEEP" = 1 ] && [[ " $* " == *" --no-fail-fast "* ]]; '
                'then exit 101; fi\n'
                'if [[ " $* " == *" --exact "* ]]; then echo "test $(printf %s "$*" '
                '| sed -E \'s/.* -- ([^ ]+) --exact.*/\\1/\') ... ok"; fi\n'
            )
            stub.chmod(0o755)
            for legs, fail_ops, fail_sweep, expected_count in cases:
                with self.subTest(legs=legs, fail_ops=fail_ops, fail_sweep=fail_sweep):
                    result = subprocess.run(
                        ["bash", "-c", "set -euo pipefail; " + wrapper + sweeps
                         + '\nprintf "tests_failed=%s\\n" "$tests_failed"'],
                        env=dict(os.environ, COV=str(stub), SHARD_LEGS=legs, RUNNER_TEMP=directory,
                                 TWO_TEST_DATABASE_URL=bootstrap,
                                 FAIL_OPS="1" if fail_ops else "0",
                                 FAIL_SWEEP="1" if fail_sweep else "0"),
                        capture_output=True, text=True, check=False, timeout=15,
                    )
                    swept = "sweep-nonignored" in legs.split()
                    extras = "sweep-extras" in legs.split()
                    tests_failed = (swept and fail_sweep) or (extras and fail_ops)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    if tests_failed:
                        self.assertIn("tests failed in a gating coverage run", result.stderr)
                        self.assertIn("tests_failed=1", result.stdout.splitlines())
                    else:
                        self.assertEqual(result.stderr, "")
                        self.assertIn("tests_failed=0", result.stdout.splitlines())
                    invocations = [line for line in result.stdout.splitlines() if "\t" in line]
                    self.assertEqual(len(invocations), expected_count, result.stdout)
                    self.assertEqual("Property suite: " in result.stdout, extras)
                    commands = []
                    for invocation in invocations:
                        url, command = invocation.split("\t", 1)
                        self.assertEqual(url, bootstrap)
                        commands.append(command)
                    isolated = [command for command in commands
                                if suite in command and f"--skip {suite}" not in command]
                    self.assertEqual(len(isolated), int(extras))
                    if swept:
                        self.assertIn("--workspace --lib --bins --tests", commands[0])
                        self.assertIn(f"--skip {suite}", commands[0])
                    if extras:
                        self.assertEqual(commands[1], isolated[0])
                        self.assertEqual(shlex.split(isolated[0]), shlex.split(
                            "llvm-cov --no-report --workspace --bin two-bot "
                            "--features two-bot-core/db --locked -- "
                            f"{suite} --test-threads=1 --skip regenerate_reference_docs"
                        ))
                    ignored = [command for command in commands if "-- --ignored" in command]
                    self.assertEqual(len(ignored), int("sweep-ignored" in legs.split()))

    def test_coverage_gating_test_verdict_fails_closed_after_upload(self):
        # The legs step keeps measuring after a test failure, exports LCOV,
        # then fails on its own exit status (never a PR-writable output); the
        # bind and upload steps still run so `patch-coverage` gets the report.
        job = self.workflows["check.yml"]["jobs"]["coverage-shard"]
        steps = job["steps"]
        names = [step.get("name") for step in steps]
        legs = steps[names.index("Patch coverage legs (shard instrumented run, no report)")]
        self.assertEqual(legs["id"], "legs")
        run = legs["run"]
        verdict = '[ "$tests_failed" -eq 0 ] || { echo "::error::gating coverage tests failed" >&2; exit 1; }'
        self.assertLess(run.index('llvm-cov report --workspace --lcov --output-path'), run.index(verdict))
        self.assertNotIn("GITHUB_OUTPUT", run)
        for value, code in (("0", 0), ("1", 1)):
            result = subprocess.run(["bash", "-e", "-c", f"tests_failed={value}; {verdict}"],
                                    capture_output=True, text=True, timeout=15)
            self.assertEqual(result.returncode, code, result.stderr)
        bind = steps[names.index("Bind shard coverage report")]
        self.assertEqual(bind["if"], "always() && !cancelled() && steps.legs.outcome != 'skipped'")
        self.assertEqual(steps[names.index("Upload shard coverage report")]["if"],
                         "always() && !cancelled() && steps.bind.outcome == 'success'")
        plan = self.workflows["check.yml"]["jobs"]["coverage-plan"]["steps"][-1]["run"]
        script = plan.split("<<'PY'\n", 1)[1].rsplit("\nPY", 1)[0]
        sweeps = ["sweep-nonignored", "sweep-ignored"]
        required_db_legs = [
            "core-feeds_store", "core-stream_live_store", "core-member_moderation_db",
            "core-channel_moderation", "discord-internal_events",
            "discord-channel_moderation_runtime", "discord-internal_channel_moderation",
            "discord-mutation_429_proves_no_effect_channel",
        ]
        plan_legs = [*sweeps, *required_db_legs]
        paired = [["sweep-nonignored:0/2", "sweep-ignored:1/2"], ["sweep-nonignored:1/2", "sweep-ignored:0/2"],
                  ["sweep-extras"]]
        sweep_cases = (
            (paired + [["core-feeds_store"]], 0),
            (paired, 1),
            (paired[:1] + paired[2:] + [["core-feeds_store"]], 1),
            (paired[:1] + [["sweep-nonignored:0/2", "sweep-ignored:1/2"]] + paired[2:]
             + [["core-feeds_store"]], 1),
            (paired + [["core-feeds_store"], ["core-feeds_store"]], 1),
            (paired[:2] + [["core-feeds_store"]], 1),
            (paired + [["sweep-extras"], ["core-feeds_store"]], 1),
            (paired[:2] + [["sweep-extras", "core-feeds_store"]], 1),
            (paired + [["sweep-extras:0/1"], ["core-feeds_store"]], 1),
            ([["sweep-nonignored:0/1", "sweep-ignored:0/1"], ["sweep-extras"], ["core-feeds_store"]], 1),
            # Keep the extras shard valid so each malformed sweep fails on its own defect.
            ([["sweep-nonignored:0/2", "sweep-ignored:1/2"], ["sweep-nonignored:0/2"],
              ["sweep-ignored:0/2", "core-feeds_store"], ["sweep-extras"]], 1),
            ([["sweep-nonignored", "sweep-ignored", "core-feeds_store"], ["sweep-extras"]], 1),
            ([["sweep-nonignored:0/1000000000", "sweep-ignored:0/1", "core-feeds_store"],
              ["sweep-extras"]], 1),
        )

        def verify_plan(legs, shards, code):
            with tempfile.TemporaryDirectory() as directory, self.subTest(legs=legs, shards=shards):
                Path(directory, "plan.json").write_text(json.dumps(
                    {"legs": legs, "shards": [legs], "execution": shards, "widened": True, "reason": "t"}))
                result = subprocess.run([sys.executable, "-c", script], cwd=directory, capture_output=True,
                                        env=dict(os.environ, GITHUB_OUTPUT=f"{directory}/out",
                                                 SWEEP_PARTITIONS="2"), timeout=15)
                self.assertEqual(result.returncode, code, result.stderr)

        for shards, code in sweep_cases:
            verify_plan(plan_legs, [*shards, *([leg] for leg in required_db_legs[1:])], code)
        # A self-consistent plan and matrix must carry every required DB leg once.
        for required in required_db_legs:
            others = [leg for leg in required_db_legs if leg != required]
            verify_plan([*sweeps, *others], [*paired, *([leg] for leg in others)], 1)
            duplicates = [*required_db_legs, required]
            verify_plan([*sweeps, *duplicates], [*paired, *([leg] for leg in duplicates)], 1)
        # Once-per-run steps run on the sweep-extras shard; the generated
        # lifecycle test is prepared on every shard that builds the sweep's
        # test targets, so every partition lists the same test binaries.
        once = "${{ contains(format(' {0} ', matrix.legs), ' sweep-extras ') }}"
        every = ("${{ contains(format(' {0} ', matrix.legs), ' sweep-nonignored ') || "
                 "contains(format(' {0} ', matrix.legs), ' sweep-nonignored:') || "
                 "contains(format(' {0} ', matrix.legs), ' sweep-extras ') }}")
        sweep_only = {step["name"]: (step["if"], step["run"].strip()) for step in steps
                      if "sweep-" in step.get("if", "")}
        self.assertEqual(sweep_only, {
            "Generate command reference and verify isolated lifecycle":
                (once, "python3 scripts/generate_command_reference.py --verify-lifecycle"),
            "prepare gateway lifecycle acceptance":
                (every, "python3 tests/gateway_lifecycle/prepare.py --prepare"),
            "cargo test (docs)": (once, "cargo test --workspace --doc --features two-bot-core/db --locked"),
            "Measure metrics RSS (local fixtures only)":
                (once, "cargo run -p two-bot-core --example metrics_rss --locked")})
        self.assertLess(names.index("prepare gateway lifecycle acceptance"), names.index(legs["name"]))
        self.assertNotIn("RSVP_REPLY_CAPTURE_DIR", str(job))

    def test_invite_saturation_isolation_in_both_lanes(self):
        suite = "invite_uses_saturation_acceptance"
        source = (ROOT / f"crates/store/tests/{suite}.rs").read_text(encoding="utf-8")
        names = set(tokio_test_names(source))
        for job_name in ("rust-tests", "coverage-shard"):
            with self.subTest(job=job_name):
                steps = self.workflows["check.yml"]["jobs"][job_name]["steps"]
                runs = [
                    (step, line)
                    for step in steps
                    for line in shell_logical_lines(step.get("run", ""))
                ]
                sweeps = [
                    line for _, line in runs
                    if "--workspace" in line and ("--tests" in line or "--test '*'" in line)
                    and "--ignored" not in line and "property_" not in line
                ]
                self.assertEqual(len(sweeps), 1)
                skips = set(re.findall(r"--skip (\S+)", sweeps[0]))
                for name in sorted(names):
                    with self.subTest(fixture=name):
                        self.assertIn(name, skips)
                replays = [(step, line) for step, line in runs if f"--test {suite}" in line]
                if job_name == "coverage-shard":
                    # The sweep block replays it whenever the planner did not
                    # select the dedicated leg, so every Rust run executes it once.
                    planned = f'[[ " ${{PLANNED_LEGS:-}} " == *" store-{suite} "* ]]'
                    fallback = [line for _, line in replays
                                if line.startswith(f"selected store-{suite} || {planned} || test_run ")]
                    self.assertEqual(len(fallback), 1)
                    self.assertEqual(fallback[0].split(" || ", 2)[2],
                                     [line for _, line in replays if line.startswith("test_run ")][0])
                    replays = [item for item in replays if item[1] not in fallback]
                self.assertEqual(len(replays), 1)
                step, replay = replays[0]
                self.assertIn("-p two-bot-store", replay)
                self.assertIn("--locked", replay)
                self.assertIn("--test-threads=1", replay)
                self.assertNotIn("--ignore-run-fail", replay)
                self.assertNotIn("--ignored", replay)
                # Neither Cargo's positional filter nor libtest's filters
                # may silently narrow the complete serial replay.
                self.assertEqual(
                    replay.split(" -- ", 1)[0],
                    f'test_run "$COV" llvm-cov --no-report -p two-bot-store --features two-bot-core/db --locked --test {suite}'
                    if job_name == "coverage-shard" else
                    f"cargo test -p two-bot-store --test {suite} --features two-bot-core/db --locked",
                )
                self.assertEqual(
                    replay.split(" -- ", 1)[1].split(),
                    ["--test-threads=1", "--skip", "regenerate_reference_docs"]
                    if job_name == "coverage-shard" else ["--test-threads=1"],
                )
                if job_name == "coverage-shard":
                    self.assertIn("--no-report", replay)
                    exports = [
                        line for line in shell_logical_lines(step["run"].rsplit(replay, 1)[0])
                        if line.startswith("export TWO_TEST_DATABASE_URL=")
                    ]
                    self.assertTrue(exports)
                    self.assertEqual(
                        exports[-1],
                        "export TWO_TEST_DATABASE_URL=postgres://agent_test@agent-testdb:5432/agent_test",
                    )
                self.assertEqual(
                    step["env"]["TWO_TEST_DATABASE_URL"],
                    "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci",
                )

    def test_coverage_shard_runs_with_db_and_includes_ignored_tests(self):
        job = self.workflows["check.yml"]["jobs"]["coverage-shard"]
        step = next(
            step for step in job["steps"]
            if step.get("name") == "Patch coverage legs (shard instrumented run, no report)"
        )
        self.assertEqual(step["env"]["SHARD_LEGS"], "${{ matrix.legs }}")
        self.assertEqual(step["env"]["SHARD_INDEX"], "${{ matrix.shard_index }}")
        self.assertNotIn("--ignore-run-fail", step["run"])
        self.assertIn("--features two-bot-core/db", step["run"])
        self.assertIn("--lib --bins --tests", step["run"])
        self.assertIn(
            "--no-report -- --ignored --test-threads=1 --skip regenerate_reference_docs",
            step["run"],
        )
        self.assertIn(
            "--locked -- channel_moderation --include-ignored --test-threads=1",
            step["run"],
        )
        self.assertIn('report_path="$GITHUB_WORKSPACE/lcov-shard-$SHARD_INDEX.info"', step["run"])
        self.assertIn('[ ! -s "$report_path" ]', step["run"])
        self.assertIn(
            'llvm-cov report --workspace --lcov --output-path "$report_path"',
            step["run"],
        )
        self.assertIn('retrying via stdout', step["run"])
        self.assertIn(
            'llvm-cov report --workspace --lcov > "$report_path"', step["run"]
        )
        self.assertNotIn("/dev/stdout", step["run"])
        # `report` without --workspace scopes to the current (root) package
        # only and excludes every crates/* member directory from the export;
        # the root library is a single const with no coverable lines, so the
        # merged report comes out empty. Every report invocation must carry
        # --workspace; the bare form must never reappear.
        self.assertNotIn("llvm-cov report --lcov", step["run"])
        # Guarded suites are measured per suite with their accepted URL and
        # merged: --no-report per run, one final report. Selected ignored runs
        # are serial and never execute the reference-docs regen.
        self.assertIn("--no-report", step["run"])
        self.assertIn("llvm-cov report --workspace --lcov", step["run"])
        # Non-ignored tests stay parallel; only the ignored sweep is serial.
        self.assertIn("-- --ignored --test-threads=1", step["run"])
        self.assertIn("--test-threads=1", step["run"])
        self.assertIn("--skip regenerate_reference_docs", step["run"])
        self.assertIn(
            "TWO_TEST_DATABASE_URL=postgres://agent_test@agent-testdb:5432/agent_test",
            step["run"],
        )
        self.assertIn(
            "TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/agent_test",
            step["run"],
        )
        self.assertIn("MEMBER_TESTDB=agent-testdb", step["run"])
        # Audit suppression needs MEMBER_TESTDB in the ignored sweep too.
        self.assertLess(
            step["run"].index("export MEMBER_TESTDB=agent-testdb"),
            step["run"].index("--no-report -- --ignored --test-threads=1"),
        )
        for target in (
            "channel_moderation_runtime",
            "internal_channel_moderation",
            "feeds_store",
            "legacy_verify_db",
            "staging_migrate_db",
            "internal_events",
            "raid_list_db",
            "reengagement_list_db",
            "member_moderation_db",
            "invite_uses_saturation_acceptance",
        ):
            with self.subTest(target=target):
                self.assertIn(target, step["run"])
        # Per-invocation pins: whole-script substring checks let one surviving
        # occurrence mask a flag dropped from another invocation (e.g.
        # --ignore-run-fail removed from either sweep). Join line
        # continuations, then assert flags on each cov_run separately.
        logical_lines = shell_logical_lines(step["run"])
        cov_runs = [line for line in logical_lines
                    if line.startswith(("cov_run ", "test_run "))]
        # cov_run's failure annotation must go to stderr: the stdout report
        # retry redirects cov_run's stdout into the lcov file.
        self.assertIn(
            'echo "::error::patch coverage measurement failed to build or report" >&2',
            step["run"],
        )
        self.assertIn(
            'echo "::error::tests failed in a gating coverage run: $*" >&2',
            step["run"],
        )
        # The sweep-extras shard's filtered runs (property suite, one exact
        # ignored fixture) also span every target; they are not sweeps.
        sweeps = [run for run in cov_runs if "--workspace --lib --bins --tests" in run
                  and "-- property_" not in run and " --exact " not in run]
        self.assertEqual(len(sweeps), 2)
        for sweep in sweeps:
            with self.subTest(sweep=sweep):
                self.assertIn("--no-report", sweep)
                self.assertIn("--features two-bot-core/db", sweep)
                self.assertIn("--locked", sweep)
        # The non-ignored sweep is the gating test run (test_run); so is the
        # ignored sweep, the per-head gate of the ignored database suites.
        [gating] = [run for run in sweeps if "-- --ignored" not in run]
        self.assertTrue(gating.startswith("test_run "), gating)
        self.assertIn("--no-fail-fast", gating)
        self.assertNotIn("--ignore-run-fail", gating)
        ignored_sweeps = [run for run in sweeps if "-- --ignored" in run]
        self.assertTrue(ignored_sweeps[0].startswith("test_run "), ignored_sweeps[0])
        self.assertNotIn("--ignore-run-fail", ignored_sweeps[0])
        self.assertEqual(len(ignored_sweeps), 1)
        self.assertIn("--test-threads=1", ignored_sweeps[0])
        self.assertIn("--skip regenerate_reference_docs", ignored_sweeps[0])
        self.assertIn(
            "--skip flags_are_guild_scoped_half_open_deduplicated_and_activity_protected",
            ignored_sweeps[0],
        )
        self.assertIn(
            "--skip list_is_guild_scoped_selector_shaped_and_read_only",
            ignored_sweeps[0],
        )
        # The stream go-live ledger suite, the internal-events DB test, the
        # legacy-verify/TLS-fence/migrate suites and the mutation-429 suite
        # share the same strict agent_test guard: they run only in their
        # dedicated agent_test runs below, never in the bootstrap sweep.
        for skipped in (
            "claim_is_owned_once_then_in_flight",
            "failed_send_releases_the_claim_for_the_retry",
            "delivered_rows_are_never_reclaimed",
            "delivered_rows_expire_only_past_the_horizon_with_the_fence_intact",
            "fresh_claim_cannot_be_reclaimed",
            "stale_unposted_claim_is_taken_over_atomically",
            "started_claim_is_never_reclaimed_even_when_stale",
            "started_send_that_provably_failed_releases_for_the_retry",
            "reclaiming_a_missing_key_claims_it_fresh",
            "database::actions_persist_rows_and_preserve_other_events_and_guilds",
            "parity_mismatch_cursor_and_read_only_acceptance",
            "legacy_verify_policy_gates_the_real_test_endpoints",
            "real_sqlx_runner_cases",
            "post_failure_unreadable_ledger_is_unknown_not_empty",
            "post_failure_readable_ledger_keeps_array_output",
            "post_apply_unreadable_ledger_is_unknown_not_empty",
            "store_failure_keeps_committed_cutover_evidence",
            "connection_count_sees_other_roles_from_plan_login",
            "single_delete_429_releases_attempt_for_same_key_retry",
            "bulk_delete_429_releases_attempt_for_same_key_retry",
            "channel_overwrite_429_releases_attempt_and_retires_only_its_seed",
            "slowmode_429_releases_attempt_for_same_and_distinct_keys",
            "unlock_429_releases_lane_but_preserves_recovery_seed",
            "lockdown_429_preserves_prior_seed_while_releasing_the_lane",
            "slowmode_5xx_and_unexpected_statuses_stay_fenced",
            "slowmode_timeout_stays_fenced",
            "cancelled_lockdown_stays_fenced_with_seed_retained",
        ):
            with self.subTest(skipped=skipped):
                self.assertIn(f"--skip {skipped}", ignored_sweeps[0])
        # The parity skip above keeps its unskipped, correctly ordered dedicated rerun.
        parity_reruns = [run for run in cov_runs if "--test legacy_verify_db" in run]
        self.assertEqual(len(parity_reruns), 1)
        self.assertIn("-- --ignored --test-threads=1", parity_reruns[0])
        self.assertNotIn(
            "--skip parity_mismatch_cursor_and_read_only_acceptance",
            parity_reruns[0],
        )
        # The parity guard accepts only the omitted-password URL. Its export
        # must occur once, before the rerun and before the later URL switch.
        parity_export = "export TWO_TEST_DATABASE_URL=postgres://agent_test@agent-testdb:5432/agent_test"
        later_export = "export TWO_TEST_DATABASE_URL=postgres://agent_test:@agent-testdb:5432/agent_test"
        self.assertEqual(logical_lines.count(parity_export), 1)
        self.assertLess(
            logical_lines.index(parity_export), logical_lines.index(parity_reruns[0])
        )
        self.assertLess(
            logical_lines.index(parity_reruns[0]), logical_lines.index(later_export)
        )
        # One MEMBER_TESTDB export serves audit suppression in the ignored
        # sweep and the dedicated member_moderation_db leg.
        member_exports = [
            index for index, line in enumerate(logical_lines)
            if line == "export MEMBER_TESTDB=agent-testdb"
        ]
        self.assertEqual(len(member_exports), 1)
        ignored_sweep_index = next(
            index for index, line in enumerate(logical_lines)
            if line.startswith("test_run ")
            and "--workspace --lib --bins --tests" in line
            and "-- --ignored" in line
        )
        member_rerun_index = next(
            index for index, line in enumerate(logical_lines)
            if "--test member_moderation_db" in line
        )
        self.assertLess(member_exports[0], ignored_sweep_index)
        self.assertLess(ignored_sweep_index, member_rerun_index)
        self.assertEqual(len([run for run in sweeps if "-- --ignored" not in run]), 1)
        main_sweep = [run for run in sweeps if "-- --ignored" not in run][0]
        # Guarded suites panic under the bootstrap URL; they run only in
        # their dedicated agent_test steps below, never in the main sweep.
        self.assertIn(
            "--skip cli_write_failure_and_crash_never_publish_prune_or_upload_a_partial_dump",
            main_sweep,
        )
        self.assertIn(
            "--skip seeded_aggregates_render_exactly_guild_scoped_and_read_only",
            main_sweep,
        )
        # Invite saturation fixtures race the parallel sweep (nanos+pid
        # schema nonce); they run only in the serial re-run below, never in
        # the main sweep. Enumerate from the Rust source so a future sixth
        # fixture cannot silently rejoin.
        saturation_source = (
            ROOT / "crates/store/tests/invite_uses_saturation_acceptance.rs"
        ).read_text()
        saturation_names = set(tokio_test_names(saturation_source))
        self.assertTrue(saturation_names, "saturation fixtures must be discovered")
        main_skips = set(re.findall(r"--skip (\S+)", main_sweep))
        for name in sorted(saturation_names):
            with self.subTest(saturation_skip=name):
                self.assertIn(name, main_skips)
        # Staging fixtures accept only the exact agent_test URL; they run in
        # the dedicated staging_migrate_db re-run below, never in this
        # two_bot_test_ci sweep. Enumerate from the Rust source so a future
        # seventh fixture cannot silently rejoin.
        staging_source = (ROOT / "crates/cutover/tests/staging_migrate_db.rs").read_text()
        staging_names = set(re.findall(r'#\[ignore[^\]]*\]\s*async fn (\w+)\(', staging_source))
        self.assertTrue(staging_names, "guarded ignored fixtures must be discovered")
        # Match complete tokens: a suffixed filter would not skip the fixture.
        broad_skips = set(re.findall(r"--skip (\S+)", ignored_sweeps[0]))
        for name in sorted(staging_names):
            with self.subTest(staging_skip=name):
                self.assertIn(name, broad_skips)
        # Mutation-429 channel fixtures run in the dedicated
        # mutation_429 rerun below, never in this two_bot_test_ci sweep.
        # Enumerate from the Rust source so a future tenth fixture cannot
        # silently rejoin.
        channel_source = (
            ROOT / "crates/discord/tests/mutation_429_proves_no_effect_channel.rs"
        ).read_text()
        channel_names = set(
            re.findall(r'#\[ignore[^\]]*\]\s*async fn (\w+)\(', channel_source)
        )
        self.assertTrue(channel_names, "guarded ignored fixtures must be discovered")
        for name in sorted(channel_names):
            with self.subTest(channel_skip=name):
                self.assertIn(name, broad_skips)
        ignored_sweep = [run for run in sweeps if "-- --ignored" in run][0]
        self.assertIn(
            "--skip list_is_guild_scoped_selector_shaped_and_read_only",
            ignored_sweep,
        )
        # Targeted re-runs: `-p` legs, plus the base-partition supplementals
        # that keep the sweep's workspace feature set (no second build).
        targeted = ("llvm-cov --no-report -p ", "llvm-cov --no-report --workspace --bin ",
                    "llvm-cov --no-report --workspace --lib --features ")
        guarded = [run for run in cov_runs if any(t in run for t in targeted)
                   and "--skip regenerate_reference_docs" in run]
        self.assertEqual(len(guarded), 17)
        isolated = [run for run in cov_runs if any(t in run for t in targeted)
                    and "--skip regenerate_reference_docs" not in run]
        self.assertEqual(
            [run.split(" -- ", 1)[1] for run in isolated],
            ["voice_rooms::tests::name_filter_acceptance --test-threads=1",
             "ticket_runtime::cursor_budget --test-threads=1"],
        )
        for run in guarded:
            with self.subTest(guarded=run):
                self.assertIn("--test-threads=1", run)
                self.assertIn("--skip regenerate_reference_docs", run)
                self.assertIn("--locked", run)
                # Deliberate: a guard panic in a guarded suite fails the step.
                self.assertNotIn("--ignore-run-fail", run)
        # needle -> carries `--features db` (core/discord suites need the db
        # feature to build their guarded targets; cutover and store suites
        # do not).
        guarded_needles = {
            "--test stream_live_store": True,
            "--test mutation_429_proves_no_effect_channel": True,
            "-- channel_moderation --include-ignored": True,
            "--test channel_moderation_runtime": True,
            "--test internal_channel_moderation": True,
            "--test feeds_store": True,
            "--test legacy_verify_db": False,
            "--test legacy_tls_fence": False,
            "--test staging_migrate_db": False,
            "--test internal_events": True,
            "--test raid_list_db": False,
            "--test reengagement_list_db": False,
            "--test game_activity_report_db": False,
            "--test member_moderation_db": True,
            "--test invite_uses_saturation_acceptance": False,
            "--test starboard_store": False,
            "--test starboard_api": False,
            "--test starboard_config_updated_at": False,
        }
        for needle, wants_db_feature in guarded_needles.items():
            with self.subTest(needle=needle):
                matches = [run for run in guarded if needle in run]
                self.assertEqual(len(matches), 1)
                self.assertIn("--test-threads=1", matches[0])
                if wants_db_feature:
                    self.assertIn("--features db", matches[0])
                else:
                    self.assertNotIn("--features db", matches[0])
                if needle == "--test staging_migrate_db":
                    for name in sorted(staging_names):
                        with self.subTest(dedicated_no_skip=name):
                            self.assertNotIn(f"--skip {name}", matches[0])
                if needle == "--test mutation_429_proves_no_effect_channel":
                    for name in sorted(channel_names):
                        with self.subTest(dedicated_no_skip=name):
                            self.assertNotIn(f"--skip {name}", matches[0])
        env_wrapped = [
            run for run in cov_runs
            if run.startswith('cov_run env -u PGPASSWORD -u PGPASSFILE -u PGOPTIONS "$COV"')
        ]
        self.assertEqual(len(env_wrapped), 1)
        self.assertIn("--test channel_moderation_runtime", env_wrapped[0])
        reports = [run for run in cov_runs if "llvm-cov report" in run]
        self.assertEqual(len(reports), 2)
        for report in reports:
            with self.subTest(report=report):
                self.assertIn("llvm-cov report --workspace --lcov", report)
        self.assertEqual(
            step["env"]["TWO_TEST_DATABASE_URL"],
            "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci",
        )
        self.assertIn("agent-testdb", job["services"])
        self.assertEqual(
            step["if"],
            "always() && !cancelled() && steps.prepare_test_databases.outcome == 'success' "
            "&& steps.verify_disposable_postgres.outcome == 'success'",
        )
        # The only uninstrumented `cargo test` is the sweep shard's doc tests.
        plain = [candidate for candidate in job["steps"]
                 if "cargo test" in str(candidate.get("run", ""))]
        self.assertEqual([candidate.get("name") for candidate in plain],
                         ["cargo test (docs)"])
        self.assertEqual(plain[0]["run"],
                         "cargo test --workspace --doc --features two-bot-core/db --locked")
        self.assertEqual(plain[0]["if"],
                         "${{ contains(format(' {0} ', matrix.legs), ' sweep-extras ') }}")
        self.assertEqual(
            next(candidate for candidate in job["steps"]
                 if candidate.get("name") == "Prepare isolated test databases")["id"],
            "prepare_test_databases",
        )
        self.assertEqual(
            next(candidate for candidate in job["steps"]
                 if candidate.get("name") == "Verify disposable Postgres defaults")["id"],
            "verify_disposable_postgres",
        )
        checkout = next(step for step in job["steps"] if step.get("uses", "").startswith("actions/checkout@"))
        # The pinned action defaults to the event ref and SHA when ref is absent.
        self.assertEqual(checkout, {
            "uses": STAGING_CHECKOUT_USES,
            "with": {"persist-credentials": "false", "fetch-depth": "1"},
        })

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

    def test_audit_db_regressions_route_through_the_ignored_coverage_sweep(self):
        suites = (
            "audit_store", "audit_service", "reconcile_bound_acceptance",
            "reconcile_bound_guard", "containment_store", "join_risk_store",
        )
        jobs = self.workflows["check.yml"]["jobs"]
        store_commands = "\n".join(
            step.get("run", "") for step in jobs["ignored-db-stores"]["steps"]
        )
        # Neither a --test target nor a name filter may re-add the duplicate.
        self.assertNotRegex(store_commands, rf"\b(?:{'|'.join(suites)})\b|--test[=\s]+['\"]?\*")
        # A package-wide discord run (no named --test, or --tests/--all-targets)
        # would also repeat both suites without naming them.
        for command in shell_logical_lines(store_commands):
            if "-p two-bot-discord" not in command:
                continue
            with self.subTest(stores_command=command):
                self.assertNotRegex(command, r"--(?:tests|all-targets)\b")
                self.assertRegex(command, r"--test[=\s]+[\w-]+|--lib\b")

        coverage = jobs["coverage-shard"]
        service = coverage["services"]["agent-testdb"]
        self.assertEqual(service["env"]["POSTGRES_USER"], "agent_test")
        self.assertEqual(service["env"]["POSTGRES_HOST_AUTH_METHOD"], "trust")
        self.assertFalse(service.get("ports"))
        steps = coverage["steps"]
        forward = next(
            index for index, step in enumerate(steps)
            if "TCP-LISTEN:5432,bind=127.0.0.1,reuseaddr,fork TCP:agent-testdb:5432"
            in step.get("run", "")
        )
        legs = next(index for index, step in enumerate(steps) if step.get("id") == "legs")
        self.assertLess(forward, legs)
        lines = shell_logical_lines(steps[legs]["run"])
        sweep = lines.index("if selected sweep-ignored; then")
        [command] = lines[sweep + 1:lines.index("fi", sweep)]
        # test_run records a failure and fails the step after measurement.
        prefix = (
            'test_run "$COV" llvm-cov --workspace --lib --bins --tests '
            '--features two-bot-core/db --locked --no-fail-fast --no-report '
            '-- --ignored --test-threads=1'
        )
        self.assertTrue(command.startswith(prefix), command)
        # Only bare `--skip NAME` pairs may follow: no filters or other forms.
        tail = shlex.split(command[len(prefix):])
        self.assertEqual(tail[::2], ["--skip"] * len(tail[1::2]))
        self.assertEqual(len(tail) % 2, 0, tail)
        skips = tail[1::2]
        for skip in skips:
            self.assertRegex(skip, r"\A[A-Za-z0-9_]+(?:::[A-Za-z0-9_]+)*(?:::)?\Z")
        executed = 0
        for suite in suites:
            source = next(ROOT.glob(f"crates/*/tests/{suite}.rs")).read_text(encoding="utf-8")
            names = ignored_test_names(suite)
            if names:
                # Fixed disposable endpoint: the job-private forward on Actions.
                for pin in (
                    'std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true")',
                    '"127.0.0.1"', '.username("agent_test")', '.password("")',
                    "PgSslMode::Disable",
                ):
                    self.assertIn(pin, source, suite)
            for name in names:
                with self.subTest(suite=suite, test=name):
                    self.assertFalse([skip for skip in skips if skip_blocks_test(skip, name)])
            executed += len(names)
        self.assertGreaterEqual(executed, 50)

    def test_internal_member_db_regressions_route_through_the_coverage_sweeps(self):
        suites = ("internal_member_store", "internal_member_moderation")
        jobs = self.workflows["check.yml"]["jobs"]
        store_commands = "\n".join(
            step.get("run", "") for step in jobs["ignored-db-stores"]["steps"]
        )
        # Neither a --test target nor a name filter may re-add the duplicate.
        self.assertNotRegex(store_commands, rf"\b(?:{'|'.join(suites)})\b|--test[=\s]+['\"]?\*")
        # A package-wide discord run (no named --test, or --tests/--all-targets)
        # would also repeat both suites without naming them.
        for command in shell_logical_lines(store_commands):
            if "-p two-bot-discord" not in command:
                continue
            with self.subTest(stores_command=command):
                self.assertNotRegex(command, r"--(?:tests|all-targets)\b")
                self.assertRegex(command, r"--test[=\s]+[\w-]+|--lib\b")

        coverage = jobs["coverage-shard"]
        steps = coverage["steps"]
        legs = next(index for index, step in enumerate(steps) if step.get("id") == "legs")
        # The sweep and the removed steps used one disposable bootstrap URL.
        self.assertEqual(
            steps[legs]["env"]["TWO_TEST_DATABASE_URL"],
            "postgres://agent_test:@agent-testdb:5432/two_bot_test_ci",
        )
        lines = shell_logical_lines(steps[legs]["run"])

        def skips_after(marker, prefix):
            start = lines.index(marker)
            [command] = lines[start + 1:lines.index("fi", start)]
            self.assertTrue(command.startswith(prefix), command)
            tail = shlex.split(command[len(prefix):])
            # Only bare `--skip NAME` pairs may follow: no filters or other forms.
            self.assertEqual(tail[::2], ["--skip"] * len(tail[1::2]))
            self.assertEqual(len(tail) % 2, 0, tail)
            return tail[1::2]

        run_prefix = (
            'test_run "$COV" llvm-cov --workspace --lib --bins --tests '
            "--features two-bot-core/db --locked --no-fail-fast --no-report --"
        )
        ignored_skips = skips_after(
            "if selected sweep-ignored; then",
            run_prefix + " --ignored --test-threads=1",
        )
        plain_skips = skips_after("if selected sweep-nonignored; then", run_prefix)
        # The bot crate enables the discord `db` feature these suites require.
        self.assertRegex(
            (ROOT / "crates/bot/Cargo.toml").read_text(),
            r'(?m)^two-bot-discord\s*=\s*\{[^\n]*features\s*=\s*\[[^\]]*"db"',
        )
        executed = 0
        for suite in suites:
            [path] = ROOT.glob(f"crates/*/tests/{suite}.rs")
            source = path.read_text(encoding="utf-8")
            self.assertIn('#![cfg(feature = "db")]', source)
            ignored = set(ignored_test_names(suite))
            tests = set(re.findall(
                r"#\[(?:tokio::)?test[^\]]*\]\s*(?:#\[[^\]]*\]\s*)*(?:pub )?(?:async )?fn (\w+)",
                source,
            ))
            self.assertLessEqual(ignored, tests)
            for name in sorted(tests):
                skips = ignored_skips if name in ignored else plain_skips
                with self.subTest(suite=suite, test=name):
                    # These integration binaries list bare names, so cargo's
                    # substring `--skip` matches only when the token is inside.
                    self.assertFalse([skip for skip in skips if skip in name])
            executed += len(tests)
        # 8 store tests plus 14 moderation tests, 11 of them offline.
        self.assertEqual(executed, 22)

    def test_coverage_shard_ignored_sweep_skips_tests_that_cannot_pass_there(self):
        # The ignored sweep gates through test_run, and the flake ledger reads
        # every FAILED line it prints as a flake. Skip exact-URL opt-ins and
        # explicitly quarantined red tests, not passing DB opt-ins in those
        # backfill suites. Names and quarantine markers come from the sources.
        # Exact-URL suites: a fail-closed run elsewhere still executes them.
        # The stream go-live ledger suite shares the strict agent_test
        # guard; its dedicated replay below stays fail-closed.
        refused_suites = (
            "legacy_tls_fence", "legacy_verify_db", "raid_list_db",
            "reengagement_list_db", "staging_migrate_db", "internal_events",
            "mutation_429_proves_no_effect_channel", "stream_live_store",
        )
        # Red acceptance suites: the store lane skips every one of them too.
        red_suites = (
            "backfill_audit_log", "backfill_bans_invites_onboarding",
            "backfill_event_users_reactions_pins",
        )
        jobs = self.workflows["check.yml"]["jobs"]
        step = next(
            step for step in jobs["coverage-shard"]["steps"]
            if step.get("name") == "Patch coverage legs (shard instrumented run, no report)"
        )
        [sweep] = [
            line for line in shell_logical_lines(step["run"])
            if line.startswith("test_run ") and "--workspace --lib --bins --tests" in line
            and "-- --ignored" in line
        ]
        sweep_skips = re.findall(r"--skip (\S+)", sweep)
        # Fail-closed command lines only: both tolerated sweeps drop out.
        runs = [
            line
            for job in jobs.values() for candidate in job.get("steps", [])
            for line in shell_logical_lines(str(candidate.get("run", "")))
            if "--ignore-run-fail" not in line
        ]
        # The required dedicated feeds leg covers this inventory once.
        expected = set(ignored_test_names("feeds_store"))
        for suite in refused_suites:
            names = ignored_test_names(suite)
            self.assertTrue(names, suite)
            expected.update(names)
            target = re.compile(rf"--test {re.escape(suite)}(?:\s|$)")
            gates = [
                re.findall(r"--skip (\S+)", line) for line in runs
                if target.search(line) and re.search(r"--(?:include-)?ignored\b", line)
            ]
            for name in names:
                with self.subTest(suite=suite, test=name):
                    self.assertTrue(
                        any(
                            not any(skip_blocks_test(skip, name) for skip in skips)
                            for skips in gates
                        ),
                        f"no fail-closed --test {suite} run executes {name}",
                    )
        [store_lane] = [line for line in runs if "--test backfill_audit_log" in line]
        store_skips = re.findall(r"--skip (\S+)", store_lane)
        quarantined = set()
        for suite in red_suites:
            quarantined.update(backfill_quarantine_members(ignored_test_reasons(suite)))
        expected.update(quarantined)
        self.assertEqual(
            set(store_skips), quarantined,
            "store skip set must match quarantine; un-skip graduated tests in the fail-closed lane",
        )
        # The internal-events DB test is skipped by its module-qualified
        # path: the bare function name would also match a same-named test
        # in any other module swept here. The qualified pin in the
        # coverage contract above keeps the narrower filter.
        expected.discard("actions_persist_rows_and_preserve_other_events_and_guilds")
        expected.add("database::actions_persist_rows_and_preserve_other_events_and_guilds")
        # The slow self-role fixture moves to the sweep-extras shard, which
        # runs exactly that ignored test, gating, in the same bootstrap env.
        moved = "self_role_runtime::tests::admission_fresh_reads_recovery_and_both_lease_renewals"
        source = (ROOT / "crates/bot/src/self_role_runtime_tests.rs").read_text(encoding="utf-8")
        self.assertRegex(source, r'#\[ignore = [^\]]*\]\s*async fn admission_fresh_reads_recovery_and_both_lease_renewals\(')
        self.assertIn('#[path = "self_role_runtime_tests.rs"]\nmod tests;',
                      (ROOT / "crates/bot/src/self_role_runtime.rs").read_text(encoding="utf-8"))
        lines = shell_logical_lines(step["run"])
        extras = lines.index("if selected sweep-extras; then")
        self.assertIn(f"test_run \"$COV\" llvm-cov --no-report --workspace --lib --bins --tests "
                      f"--features two-bot-core/db --locked -- {moved} --exact --ignored --test-threads=1",
                      lines[extras:lines.index("fi", extras)])
        expected.add(moved)
        self.assertEqual(len(sweep_skips), len(set(sweep_skips)))
        self.assertEqual(set(sweep_skips) - {"regenerate_reference_docs"}, expected)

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

    def test_fixed_backfill_family_can_leave_coverage_and_store_skip_sets(self):
        reasons = ignored_test_reasons
        for suite in BACKFILL_QUARANTINE_SUITES:
            fixed = set(ignored_test_names(suite))
            current = {}
            for candidate in BACKFILL_QUARANTINE_SUITES:
                current.update(reasons(candidate))
            for name in fixed:
                current[name] = '#[ignore = "requires authorized TEST_DATABASE_URL"]'
            pinned = {name: ref for name, ref in BACKFILL_QUARANTINE.items() if name not in fixed}
            mutated = deepcopy(self.workflows)
            for workflow in ("check.yml", "nightly.yml"):
                for job in mutated[workflow]["jobs"].values():
                    for step in job.get("steps", []):
                        if "run" in step:
                            for name in fixed:
                                step["run"] = step["run"].replace(f"--skip {name}", "")
            store = next(
                step for job in mutated["check.yml"]["jobs"].values()
                for step in job.get("steps", [])
                if "--test backfill_audit_log" in step.get("run", "")
            )
            nightly = next(
                step for step in mutated["nightly.yml"]["jobs"]["sweep-plan"]["steps"]
                if step.get("name") == "Full workspace sweep including ignored tests"
            )
            with patch.object(self, "workflows", mutated), patch(
                f"{__name__}.ignored_test_reasons",
                side_effect=lambda candidate: (
                    {name: current[name] for name in fixed}
                    if candidate == suite else reasons(candidate)
                ),
            ), patch(f"{__name__}.BACKFILL_QUARANTINE", pinned):
                # Proper graduation keeps the DB opt-in and un-skips all three sites.
                with self.subTest(suite=suite, graduation="complete"):
                    self.test_coverage_shard_ignored_sweep_skips_tests_that_cannot_pass_there()
                    self._assert_backfill_quarantine_skip_sites(current)
                    self.assertEqual(backfill_quarantine_errors(pinned, current), [])
                name = sorted(fixed)[0]
                for site, step in (("store", store), ("nightly", nightly)):
                    original = step["run"]
                    # Cargo also accepts substring and module-qualified skips.
                    for token in (name, name[:-1], f"database::{name}"):
                        with self.subTest(suite=suite, site=site, stale_skip=token):
                            step["run"] = original.rstrip() + f" --skip {token}"
                            try:
                                message = (
                                    "store skip set must match quarantine" if site == "store"
                                    else "un-skip graduated backfill tests in the nightly sweep"
                                )
                                with self.assertRaisesRegex(AssertionError, message):
                                    self._assert_backfill_quarantine_skip_sites(current)
                                if site == "store":
                                    with self.assertRaisesRegex(AssertionError, message):
                                        self.test_coverage_shard_ignored_sweep_skips_tests_that_cannot_pass_there()
                            finally:
                                step["run"] = original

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

    def test_backfill_quarantine_is_tracked_counted_and_shrink_only(self):
        # TOG-34944: the 15 nowhere-run red backfill tests are quarantined,
        # never silent. Tracked: each ignore reason carries its build card.
        # Counted: the pin asserts 15. Shrink-only: growth fails, and a fix
        # ratchets the pin down in the same PR.
        self.assertEqual(len(BACKFILL_QUARANTINE), 15)
        current = {}
        for suite in BACKFILL_QUARANTINE_SUITES:
            current.update(ignored_test_reasons(suite))
        self.assertEqual(backfill_quarantine_errors(BACKFILL_QUARANTINE, current), [])
        self._assert_backfill_quarantine_skip_sites(current)
        # Both workflow comments restate the quarantine at test granularity
        # with tracking refs: every name and every ref appears in a `#`
        # comment line, so the prose cannot drift from the pin.
        for workflow in ("check.yml", "nightly.yml"):
            comments = "\n".join(
                line
                for line in (ROOT / ".github/workflows" / workflow).read_text().splitlines()
                if line.strip().startswith("#")
            )
            for name in sorted(BACKFILL_QUARANTINE):
                with self.subTest(workflow=workflow, comment=name):
                    self.assertIn(name, comments)
            for ref in sorted(set(BACKFILL_QUARANTINE.values())):
                with self.subTest(workflow=workflow, comment=ref):
                    self.assertIn(ref, comments)

    def test_fail_closed_gate_sees_qualified_skip_tokens(self):
        # Cargo matches --skip against the full test path, so a qualified
        # token on every fail-closed gate must read as blocking even though
        # the bare fn name never contains the `::` qualifier.
        name = "actions_persist_rows_and_preserve_other_events_and_guilds"
        qualified = f"database::{name}"
        self.assertIn(name, ignored_test_names("internal_events"))
        self.assertTrue(skip_blocks_test(qualified, name))
        self.assertTrue(skip_blocks_test(name, name))
        self.assertFalse(skip_blocks_test("regenerate_reference_docs", name))
        # The old `skip in name` check missed the qualified form entirely.
        self.assertNotIn(qualified, name)
        mutated = deepcopy(self.workflows)
        jobs = mutated["check.yml"]["jobs"]
        jobs.pop("coverage-archive-shard")
        touched = 0
        for job in jobs.values():
            for candidate in job.get("steps", []):
                run = str(candidate.get("run", ""))
                if "--test internal_events" not in run:
                    continue
                rewritten = []
                for line in shell_logical_lines(run):
                    if ("--test internal_events" in line
                            and "--ignore-run-fail" not in line
                            and re.search(r"--(?:include-)?ignored\b", line)):
                        line = f"{line} --skip {qualified}"
                        touched += 1
                    rewritten.append(line)
                candidate["run"] = "\n".join(rewritten)
        self.assertEqual(touched, 1)
        runs = [
            line
            for job in jobs.values() for candidate in job.get("steps", [])
            for line in shell_logical_lines(str(candidate.get("run", "")))
            if "--ignore-run-fail" not in line
        ]
        target = re.compile(r"--test internal_events(?:\s|$)")
        gates = [
            re.findall(r"--skip (\S+)", line) for line in runs
            if target.search(line) and re.search(r"--(?:include-)?ignored\b", line)
        ]
        self.assertEqual(len(gates), 1)
        self.assertTrue(all(qualified in skips for skips in gates))
        self.assertFalse(
            any(
                not any(skip_blocks_test(skip, name) for skip in skips)
                for skips in gates
            ),
        )

    def test_coverage_replays_strict_agent_test_targets_and_fails_closed(self):
        job = self.workflows["check.yml"]["jobs"]["coverage-shard"]
        step = next(
            step for step in job["steps"]
            if step.get("name") == "Patch coverage legs (shard instrumented run, no report)"
        )
        run = step["run"]
        wrapper = run[run.index("cov_run() {"):run.index("# Main sweep")]
        # The section URL export and its legs are shard-guarded: execute from
        # the section guard opener through the last leg's `fi`, so the block
        # stays syntactically balanced.
        guard = run.index("if selected_any core-stream_live_store")
        export = run.index("export TWO_TEST_DATABASE_URL=postgres://agent_test@")
        self.assertLess(guard, export)
        start = guard
        end = run.index("if selected_any discord-internal_events")
        # Execute the real replay block and failure wrapper, but replace Cargo
        # with a fixture that records its arguments and effective target URL.
        # Only the selected legs execute.
        targets = (
            "--test stream_live_store",
            "--test mutation_429_proves_no_effect_channel",
            "-- channel_moderation",
        )
        legs = "core-stream_live_store discord-mutation_429_proves_no_effect_channel core-channel_moderation"
        with tempfile.TemporaryDirectory() as directory:
            stub = Path(directory) / "cargo-llvm-cov"
            stub.write_text(
                '#!/bin/bash\nprintf "%s %s\\n" "$TWO_TEST_DATABASE_URL" "$*"\n'
                'if [ -n "$FAIL_TARGET" ] && [[ " $* " == *" $FAIL_TARGET "* ]]; '
                'then exit 23; fi\n'
            )
            stub.chmod(0o755)
            for failure in ("", *targets):
                with self.subTest(failure=failure):
                    result = subprocess.run(
                        ["bash", "-c",
                         f"set -euo pipefail; SHARD_LEGS='{legs}'; " + wrapper + run[start:end]],
                        env=dict(os.environ, COV=str(stub), FAIL_TARGET=failure),
                        capture_output=True, text=True, check=False,
                    )
                    if failure:
                        self.assertEqual(result.returncode, 1)
                        self.assertIn("patch coverage measurement failed", result.stderr)
                    else:
                        self.assertEqual(result.returncode, 0, result.stderr)
                        invocations = result.stdout.splitlines()
                        self.assertEqual(len(invocations), len(targets), result.stdout)
                        for target in targets:
                            matches = [
                                line for line in invocations
                                if f" {target} " in line
                            ]
                            self.assertEqual(len(matches), 1, target)
                            self.assertTrue(matches[0].startswith(
                                "postgres://agent_test@agent-testdb:5432/agent_test "
                            ))
                            self.assertIn("--no-report", matches[0])
                            self.assertIn("--features db", matches[0])
                            self.assertIn("--locked", matches[0])
                            self.assertIn("--test-threads=1", matches[0])
                            self.assertRegex(matches[0], r"-- (?:channel_moderation )?--(?:include-)?ignored(?: |$)")
                            self.assertNotIn("--ignore-run-fail", matches[0])

    def test_core_channel_moderation_has_one_dedicated_check_run(self):
        jobs = self.workflows["check.yml"]["jobs"]
        dedicated = [
            (job_id, line)
            for job_id, job in jobs.items()
            for step in job.get("steps", [])
            for line in shell_logical_lines(str(step.get("run", "")))
            if re.search(r"-p two-bot-core\b.*\s+channel_moderation(?=\s|$)", line)
        ]
        command = (
            'cov_run "$COV" llvm-cov --no-report -p two-bot-core --features db --locked '
            '-- channel_moderation --include-ignored --test-threads=1 --skip regenerate_reference_docs'
        )
        # coverage-archive-shard replays the coverage-shard legs.
        self.assertEqual(dedicated, [("coverage-shard", command), ("coverage-archive-shard", command)])

    def test_internal_events_has_one_required_dedicated_check_route(self):
        jobs = self.workflows["check.yml"]["jobs"]
        routes = [
            (job_id, step)
            for job_id, job in jobs.items()
            for step in job.get("steps", [])
            for command in shell_logical_lines(step.get("run", ""))
            if re.search(r"--test[ =]internal_events\b", command)
        ]
        # The archive shard reuses the coverage-shard steps; only its matrix differs.
        self.assertEqual([job_id for job_id, _ in routes], ["coverage-shard", "coverage-archive-shard"])
        self.assertEqual(jobs["coverage-archive-shard"]["steps"], jobs["coverage-shard"]["steps"])
        step = routes[0][1]
        self.assertEqual(step["name"], "Patch coverage legs (shard instrumented run, no report)")
        self.assertNotIn("continue-on-error", step)
        for job_id, result_var in (("coverage-shard", "COVERAGE_SHARD_RESULT"),
                                   ("coverage-archive-shard", "COVERAGE_ARCHIVE_SHARD_RESULT")):
            self.assertNotIn("continue-on-error", jobs[job_id])
            self.assertIn(job_id, jobs["ci-ok"]["needs"])
            self.assertEqual(
                jobs["ci-ok"]["steps"][0]["env"][result_var],
                f"${{{{ needs.{job_id}.result }}}}",
            )
        # Archive shards take only fixed sweep partitions, so the leg never runs there.
        plan = jobs["coverage-plan"]["steps"][-1]["run"]
        archive = re.search(r'archive = \[entry for entry in include if entry\["legs"\] in \((.*?)\)\]',
                            plan, re.S)
        self.assertIsNotNone(archive)
        tokens = " ".join(re.findall(r'"([^"]*)"', archive.group(1))).split()
        self.assertTrue(tokens)
        self.assertTrue(all(token.startswith("sweep-") for token in tokens), tokens)

    def test_internal_events_coverage_leg_runs_serially_with_guarded_url_and_fails_closed(self):
        job = self.workflows["check.yml"]["jobs"]["coverage-shard"]
        step = next(
            step for step in job["steps"]
            if step.get("name") == "Patch coverage legs (shard instrumented run, no report)"
        )
        run = step["run"]
        wrapper = run[run.index("cov_run() {"):run.index("# Main sweep")]
        block = run[run.index("if selected_any discord-internal_events"):
                    run.index("if selected cutover-raid_list_db; then")]
        target_url = "postgres://agent_test:@agent-testdb:5432/agent_test"
        command = (
            "llvm-cov --no-report -p two-bot-discord --features db --locked "
            "--test internal_events -- --include-ignored --test-threads=1 "
            "--skip regenerate_reference_docs"
        )
        with tempfile.TemporaryDirectory() as directory:
            stub = Path(directory) / "cargo-llvm-cov"
            stub.write_text(
                '#!/bin/bash\nprintf "%s\\t%s\\n" "$TWO_TEST_DATABASE_URL" "$*"\n'
                'exit "$COV_STATUS"\n'
            )
            stub.chmod(0o755)
            for legs, status, selected in (
                ("core-feeds_store", "0", False),
                ("cutover-raid_list_db", "0", False),
                ("discord-internal_events", "0", True),
                ("core-feeds_store discord-internal_events", "23", True),
            ):
                with self.subTest(legs=legs, status=status):
                    result = subprocess.run(
                        ["bash", "-c", "set -euo pipefail\n" + wrapper + block
                         + 'printf "after internal_events\\n"'],
                        env=dict(os.environ, COV=str(stub), COV_STATUS=status, SHARD_LEGS=legs,
                                 TWO_TEST_DATABASE_URL="postgres://agent_test:@agent-testdb:5432/two_bot_test_ci"),
                        capture_output=True, text=True, check=False, timeout=15,
                    )
                    expected = [f"{target_url}\t{command}"] if selected else []
                    if status == "0":
                        expected.append("after internal_events")
                        self.assertEqual(result.returncode, 0, result.stderr)
                        self.assertEqual(result.stderr, "")
                    else:
                        self.assertEqual(result.returncode, 1, result.stderr)
                        self.assertIn("patch coverage measurement failed", result.stderr)
                    self.assertEqual(result.stdout.splitlines(), expected)

    def test_cutover_db_targets_have_no_duplicate_required_lane(self):
        jobs = self.workflows["check.yml"]["jobs"]
        cutover_targets = (
            "raid_list_db", "reengagement_list_db", "game_activity_report_db",
            "legacy_verify_db", "legacy_tls_fence", "staging_migrate_db",
        )
        for job_id, job in jobs.items():
            if job_id in {"coverage-shard", "coverage-archive-shard"}:
                continue
            for step in job.get("steps", []):
                for target in cutover_targets:
                    self.assertNotRegex(
                        step.get("run", ""), rf"--test\s+{target}\b",
                        f"{job_id} duplicates the coverage leg for {target}",
                    )

    def test_discord_channel_targets_are_gated_by_disposable_coverage_shards(self):
        jobs = self.workflows["check.yml"]["jobs"]
        coverage = jobs["coverage-shard"]
        stores = jobs["ignored-db-stores"]
        self.assertEqual(coverage["if"], stores["if"])
        self.assertIn("coverage-shard", jobs["ci-ok"]["needs"])
        self.assertEqual(coverage["env"]["TWO_DATABASE_TLS"], "local-only")
        service = coverage["services"]["agent-testdb"]
        self.assertNotIn("ports", service)
        self.assertEqual(
            {key: service["env"].get(key) for key in
             ("POSTGRES_USER", "POSTGRES_DB", "POSTGRES_HOST_AUTH_METHOD")},
            {"POSTGRES_USER": "agent_test", "POSTGRES_DB": "agent_test",
             "POSTGRES_HOST_AUTH_METHOD": "trust"},
        )
        for target in (
            "channel_moderation_runtime",
            "internal_channel_moderation",
            "mutation_429_proves_no_effect_channel",
        ):
            for job_id, job in jobs.items():
                # coverage-archive-shard reuses the coverage-shard steps.
                if job_id in ("coverage-shard", "coverage-archive-shard"):
                    continue
                with self.subTest(target=target, job=job_id):
                    for step in job.get("steps", []):
                        self.assertNotRegex(step.get("run", ""), rf"--test[ =]+{target}\b")

    def test_audit_suppression_runs_in_the_ignored_sweep_and_clippy_in_check(self):
        jobs = self.workflows["check.yml"]["jobs"]
        # The standalone job repeated `check`'s DB-feature Clippy and ran one
        # test the ignored sweep already passes.
        self.assertNotIn("moderation-db", jobs)
        self.assertNotIn("moderation-db", jobs["ci-ok"]["needs"])
        clippy = "cargo clippy -p two-bot-core --features db --all-targets --locked -- -D warnings"
        self.assertEqual(
            [step["run"] for step in jobs["check"]["steps"] if step.get("run") == clippy],
            [clippy],
        )
        self.assertEqual(jobs["check"]["steps"][
            next(i for i, s in enumerate(jobs["check"]["steps"]) if s.get("run") == clippy)
        ]["if"], "needs.job-inputs.outputs.rust != 'false'")
        for job_id, job in jobs.items():
            if job_id in {"coverage-shard", "coverage-archive-shard"}:
                continue
            for step in job.get("steps", []):
                self.assertNotRegex(
                    step.get("run", ""),
                    r"--test\s+member_(?:audit_suppression|moderation)_db\b", job_id)
        # The sweep must still reach the ignored test: no skip may block it, and
        # it needs the disposable endpoint exported before the sweep runs.
        names = ignored_test_names("member_audit_suppression_db")
        self.assertEqual(names, ["postgres_completion_loss_suppresses_redundant_in_progress_audit"])
        step = next(
            step for step in jobs["coverage-shard"]["steps"]
            if step.get("name") == "Patch coverage legs (shard instrumented run, no report)"
        )
        lines = shell_logical_lines(step["run"])
        sweep = lines.index("if selected sweep-ignored; then")
        [command] = lines[sweep + 1:lines.index("fi", sweep)]
        # The test binary needs the db feature and the ignored tests selected.
        self.assertIn("--features two-bot-core/db", command)
        self.assertIn("-- --ignored", command)
        skips = re.findall(r"--skip (\S+)", command)
        for name in names:
            self.assertFalse([skip for skip in skips if skip_blocks_test(skip, name)])
        self.assertLess(lines.index("export MEMBER_TESTDB=agent-testdb"), sweep)

    def test_ignored_feeds_store_has_one_ci_route(self):
        names = ignored_test_names("feeds_store")
        self.assertTrue(names)
        targeted = []
        for workflow in ("check.yml", "nightly.yml"):
            for job_id, job in self.workflows[workflow]["jobs"].items():
                for step in job.get("steps", []):
                    for command in shell_logical_lines(step.get("run", "")):
                        if not re.search(r"-- (?:--\S+\s+)*--(?:include-)?ignored\b", command):
                            continue
                        if re.search(r"--test[ =]feeds_store\b", command):
                            targeted.append((workflow, job_id))
                        if "--workspace" in command or "nightly_partition.py plan " in command:
                            skips = set(re.findall(r"--skip (\S+)", command))
                            self.assertLessEqual(set(names), skips, f"{workflow}/{job_id}")
        self.assertEqual(targeted, [("check.yml", "coverage-shard"), ("check.yml", "coverage-archive-shard")])

    def test_ignored_starboard_targets_have_one_dedicated_ci_route(self):
        targets = ("starboard_store", "starboard_api", "starboard_config_updated_at")
        for target in targets:
            with self.subTest(target=target):
                self.assertTrue(ignored_test_names(target))
                target_arg = re.compile(rf"--test(?:\s+|=){target}(?=\s|$)")
                routes = [
                    (workflow, job_id, step.get("id"))
                    for workflow, spec in self.workflows.items()
                    for job_id, job in spec["jobs"].items()
                    for step in job.get("steps", [])
                    for command in shell_logical_lines(step.get("run", ""))
                    if not command.startswith("#") and target_arg.search(command)
                ]
                self.assertEqual(routes, [("check.yml", "coverage-shard", "legs"),
                                          ("check.yml", "coverage-archive-shard", "legs")])

    def test_coverage_shard_rejects_unknown_leg_before_replay(self):
        job = self.workflows["check.yml"]["jobs"]["coverage-shard"]
        step = next(
            step for step in job["steps"]
            if step.get("name") == "Patch coverage legs (shard instrumented run, no report)"
        )
        run = step["run"]
        wrapper = run[run.index("cov_run() {"):run.index("# Main sweep")]
        result = subprocess.run(
            ["bash", "-c", "set -euo pipefail; " + wrapper],
            env=dict(os.environ, SHARD_LEGS="unknown-leg"),
            capture_output=True, text=True, check=False, timeout=15,
        )
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("::error::unknown coverage leg: unknown-leg", result.stderr)
        self.assertEqual(result.stdout, "")

    def test_coverage_selection_oracles_reject_fail_open_mutants(self):
        mutations = (
            ("test_coverage_replays_strict_agent_test_targets_and_fails_closed",
             "*) return 1 ;;", "*) return 0 ;;"),
            ("test_coverage_shard_rejects_unknown_leg_before_replay",
             'echo "::error::unknown coverage leg: $leg" >&2; exit 1 ;;',
             'echo "::error::unknown coverage leg: $leg" >&2; ;;'),
        )
        for method, old, new in mutations:
            with self.subTest(mutant=old):
                mutated = deepcopy(self.workflows)
                step = next(
                    step for step in mutated["check.yml"]["jobs"]["coverage-shard"]["steps"]
                    if step.get("name") == "Patch coverage legs (shard instrumented run, no report)"
                )
                self.assertEqual(step["run"].count(old), 1)
                step["run"] = step["run"].replace(old, new)
                probe = WorkflowTests(method)
                probe.workflows = mutated
                result = unittest.TestResult()
                # A separate TestResult captures failures inside subTest too;
                # the actual workflow file remains untouched.
                with patch.object(probe, "setUp", return_value=None):
                    probe.run(result)
                self.assertEqual(result.errors, [])
                self.assertEqual(len(result.failures), 1, result.failures)
                self.assertEqual(result.testsRun, 1)

    def test_coverage_plan_emits_the_shard_matrix(self):
        # The planner selects the legs (changed crates plus reverse
        # dependents; full set on workspace-wide changes, pushes to main and
        # schedules) and partitions them into shards. The matrix it emits
        # drives the coverage-shard job; empty shards are dropped so every
        # matrix entry runs at least one leg.
        job = self.workflows["check.yml"]["jobs"]["coverage-plan"]
        self.assertEqual(job.get("name"), "coverage plan")
        self.assertEqual(job.get("permissions"), {"contents": "read"})
        self.assertIn("job-inputs", job.get("needs", []))
        self.assertIn("needs.job-inputs.outputs.rust != 'false'", job.get("if", ""))
        self.assertEqual(job.get("runs-on"), expected_runner("check.yml", "coverage-plan"))
        checkout = job["steps"][0]["with"]
        self.assertEqual(checkout.get("persist-credentials"), "false")
        self.assertEqual(checkout.get("fetch-depth"),
                         "${{ !github.event.merge_group.base_sha && github.event.pull_request && 2 || 0 }}")
        outputs = job.get("outputs", {})
        for key in ("matrix", "expected-shards", "legs", "widened", "reason"):
            self.assertIn(key, outputs)
        self.assertIn("steps.plan.outputs.matrix", outputs["matrix"])
        self.assertIn("steps.plan.outputs.expected-shards", outputs["expected-shards"])
        step = next(step for step in job["steps"] if step.get("id") == "plan")
        self.assertEqual(step.get("name"), "Plan coverage shards")
        self.assertEqual(step["env"]["PLAN_BASE"],
                         "${{ github.event.merge_group.base_sha || "
                         "(github.event.pull_request && format('{0}^1', github.sha)) || "
                         "github.event.before || 'origin/main' }}")
        self.assertEqual(step["env"]["PLAN_HEAD"], "${{ github.sha }}")
        self.assertIn("scripts/ci/plan-coverage-shards.py", step["run"])
        self.assertIn('--shards "$dedicated_shards" --sweep-partitions "$SWEEP_PARTITIONS"', step["run"])
        self.assertEqual(step["env"]["PLAN_EVENT"], "${{ github.event_name }}")
        self.assertIn("--output plan.json", step["run"])
        self.assertIn('"shard_index"', step["run"])
        self.assertIn('"legs"', step["run"])
        self.assertIn("expected-shards", step["run"])
        # Empty shards never reach the matrix: a shard with no legs would
        # export an empty LCOV and fail the merge.
        self.assertIn("if shard", step["run"])

    def test_coverage_shard_matrix_comes_from_the_plan(self):
        job = self.workflows["check.yml"]["jobs"]["coverage-shard"]
        build = self.workflows["check.yml"]["jobs"]["coverage-build"]
        replay = self.workflows["check.yml"]["jobs"]["coverage-archive-shard"]
        self.assertEqual(build["container"], job["container"])
        self.assertEqual(replay["container"], job["container"] | {"env": job["env"]})
        self.assertEqual((replay["steps"], replay["needs"]), (job["steps"], [*job["needs"], "coverage-build"]))
        download = next(step for step in replay["steps"] if step.get("uses", "").startswith("actions/download-artifact@"))
        self.assertEqual((download["if"], download["with"]["name"]), ("github.job == 'coverage-archive-shard'", "${{ env.COVERAGE_BUILD_NAME }}"))
        self.assertEqual(build["steps"][-1]["with"]["name"], build["outputs"]["archive-name"])
        self.assertEqual(job.get("name"), "coverage shard")
        self.assertEqual(job.get("permissions"), {"contents": "read"})
        self.assertIn("job-inputs", job.get("needs", []))
        self.assertIn("coverage-plan", job.get("needs", []))
        self.assertIn("needs.job-inputs.outputs.rust != 'false'", job.get("if", ""))
        strategy = job.get("strategy", {})
        # BaseLoader keeps scalars as strings; "false" disables fail-fast so
        # every shard reports its own verdict and timing.
        self.assertEqual(strategy.get("fail-fast"), "false")
        self.assertIn("needs.coverage-plan.outputs.matrix", strategy.get("matrix", ""))
        self.assertIn("needs.coverage-plan.outputs.local-matrix", strategy.get("matrix", ""))
        self.assertIn("needs.coverage-plan.outputs.archive-matrix", replay["strategy"]["matrix"])
        self.assertEqual(job.get("runs-on"), expected_runner("check.yml", "coverage-shard"))
        upload = next(
            step for step in job["steps"]
            if step.get("name") == "Upload shard coverage report"
        )
        self.assertIn("actions/upload-artifact@", upload.get("uses", ""))
        self.assertEqual(upload["with"]["name"], "coverage-shard-${{ matrix.shard_index }}")
        self.assertEqual(upload["with"]["path"].splitlines(), [
            "lcov-shard-${{ matrix.shard_index }}.info",
            "lcov-shard-${{ matrix.shard_index }}.identity",
        ])
        self.assertEqual(upload["with"]["if-no-files-found"], "error")
        self.assertEqual(upload["with"].get("overwrite"), "true")
        bind = next(step for step in job["steps"] if step.get("name") == "Bind shard coverage report")
        self.assertLess(job["steps"].index(bind), job["steps"].index(upload))
        self.assertEqual(bind["env"]["COVERAGE_SELECTOR"], "${{ toJSON(needs.job-inputs.outputs) }}")
        self.assertEqual(bind["env"]["COVERAGE_MATRIX"], "${{ needs.coverage-plan.outputs.matrix }}")
        self.assertEqual(bind["env"]["EXPECTED_SHARDS"], "${{ needs.coverage-plan.outputs.expected-shards }}")
        self.assertEqual(bind["env"]["SHARD_INDEX"], "${{ matrix.shard_index }}")
        self.assertEqual(bind["env"]["SHARD_LEGS"], "${{ matrix.legs }}")

    def test_coverage_shard_leg_selection_matches_the_planner(self):
        # Every planner leg id guards exactly one legs block, and the
        # unknown-id validation list matches the planner's FULL_LEGS: a leg
        # the planner can emit but no guard runs would silently
        # under-measure its crates, and an id the guards accept but the
        # planner never emits is dead code.
        import importlib.util
        spec = importlib.util.spec_from_file_location(
            "shard_planner", ROOT / "scripts/ci/plan-coverage-shards.py")
        planner = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(planner)
        expected = [leg["id"] for leg in planner.FULL_LEGS]
        job = self.workflows["check.yml"]["jobs"]["coverage-shard"]
        step = next(
            step for step in job["steps"]
            if step.get("name") == "Patch coverage legs (shard instrumented run, no report)"
        )
        run = step["run"]
        self.assertIn("selected() {", run)
        self.assertIn("selected_any() {", run)
        self.assertIn("::error::unknown coverage leg", run)
        for leg_id in expected:
            with self.subTest(leg=leg_id):
                self.assertEqual(
                    run.count(f"if selected {leg_id}; then"), 1,
                    f"leg {leg_id} must guard exactly one block")
        # The sweep-extras shard is execution layout, not a planned leg.
        self.assertEqual(run.count(f"if selected {planner.EXTRAS_LEG}; then"), 1)
        guards = set(re.findall(r"if selected ([a-z0-9_-]+); then", run))
        self.assertEqual(guards, {*expected, planner.EXTRAS_LEG})
        validated = re.search(r'case " ([a-z0-9_ -]+) " in', run)[1].split()
        self.assertEqual(validated, [*expected[:2], planner.EXTRAS_LEG, *expected[2:]])

    def test_coverage_planner_sweep_commands_match_executed_commands_with_every_skip(self):
        spec = importlib.util.spec_from_file_location(
            "sweep_shard_planner", ROOT / "scripts/ci/plan-coverage-shards.py")
        planner = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(planner)
        step = next(
            step for step in self.workflows["check.yml"]["jobs"]["coverage-shard"]["steps"]
            if step.get("name") == "Patch coverage legs (shard instrumented run, no report)"
        )
        sweeps = [leg for leg in planner.FULL_LEGS
                  if leg["id"] in ("sweep-nonignored", "sweep-ignored")]
        self.assertEqual([leg["id"] for leg in sweeps], ["sweep-nonignored", "sweep-ignored"])
        sweeps.append({"id": planner.EXTRAS_LEG, "command": planner.EXTRAS_COMMANDS[0],
                       "supplemental_commands": planner.EXTRAS_COMMANDS[1:]})
        for leg in sweeps:
            with self.subTest(leg=leg["id"]):
                [block] = re.findall(
                    rf"if selected {re.escape(leg['id'])}; then\n(.*?)\nfi",
                    step["run"], re.DOTALL,
                )
                commands = [line for line in shell_logical_lines(block)
                            if line.startswith(("cov_run ", "test_run "))]
                executed = [
                    ["cargo" if token == "$COV" else token
                     for token in shlex.split(command)[1:]]
                    for command in commands
                ]
                described = [leg["command"], *leg.get("supplemental_commands", [])]
                self.assertEqual([shlex.split(command) for command in described], executed,
                                 f"{leg['id']} must describe every actual command, including all skips")
                supplemental = leg.get("supplemental_commands", [])
                if leg["id"] == "sweep-nonignored":
                    self.assertIn("--no-fail-fast", leg["command"])
                    self.assertNotIn("--ignore-run-fail", leg["command"])
                    self.assertEqual(supplemental, [])
                elif leg["id"] == planner.EXTRAS_LEG:
                    self.assertEqual(supplemental, [
                        "cargo llvm-cov --no-report --workspace --bin two-bot "
                        "--features two-bot-core/db --locked -- "
                        "settings_jobs::tests::ops_overrides_acceptance_tests:: "
                        "--test-threads=1 --skip regenerate_reference_docs",
                        "cargo llvm-cov --no-report --workspace --lib "
                        "--features two-bot-core/db --locked -- "
                        "voice_rooms::tests::name_filter_acceptance --test-threads=1",
                        "cargo llvm-cov --no-report --workspace --bin two-bot "
                        "--features two-bot-core/db --locked -- "
                        "ticket_runtime::cursor_budget --test-threads=1",
                        "cargo llvm-cov --no-report --workspace --lib --bins --tests "
                        "--features two-bot-core/db --locked -- property_",
                    ])
                else:
                    self.assertEqual(supplemental, [])
        self.assertEqual(len(planner.FULL_LEGS), 17)
        # The serial invite-saturation replay is its own store leg; its
        # guarded block must run exactly the command the planner describes.
        invite = planner.FULL_LEGS[16]
        self.assertEqual(invite["id"], "store-invite_uses_saturation_acceptance")
        self.assertEqual(invite["crates"], ["two-bot-store"])
        self.assertEqual(
            invite["command"],
            "cargo llvm-cov --no-report -p two-bot-store --features two-bot-core/db "
            "--locked --test invite_uses_saturation_acceptance -- --test-threads=1 "
            "--skip regenerate_reference_docs",
        )
        self.assertEqual(invite.get("supplemental_commands", []), [])
        [invite_block] = re.findall(
            rf"if selected {re.escape(invite['id'])}; then\n(.*?)\nfi",
            step["run"], re.DOTALL,
        )
        self.assertEqual(
            [["cargo" if token == "$COV" else token for token in shlex.split(line)[1:]]
             for line in shell_logical_lines(invite_block) if line.startswith("test_run ")],
            [shlex.split(invite["command"])],
        )

    def test_every_rust_cache_restore_requires_a_trusted_cache_scope(self):
        expected = {
            "check.yml": (TRUSTED_CACHE_SCOPE, (
                "check", "rust-tests", "coverage-shard", "ignored-db-stores",
                "coverage-build", "coverage-archive-shard",
                "ignored-db-runtime", "fuzz-compile",
            )),
            "reusable-rust-nextest.yml": (
                "!(github.ref == 'refs/heads/main' && (github.event_name == 'push' "
                "|| github.event_name == 'workflow_dispatch')) && inputs.trusted-cache == 'true'",
                ("nextest",)),
        }
        for name, (guard, expected_jobs) in expected.items():
            restore_jobs = []
            for job_id, job in self.workflows[name]["jobs"].items():
                for step in job.get("steps", []):
                    if not str(step.get("uses", "")).startswith("Swatinem/rust-cache@"):
                        continue
                    restore_jobs.append(job_id)
                    with self.subTest(workflow=name, job=job_id):
                        # Exact forms only: a looser suffix match would pass
                        # `x || y && guard`, which restores the cache when x holds.
                        self.assertIn(str(step.get("if", "")), {
                            guard, *(f"{prefix} && {guard}" for prefix in CACHE_RESTORE_PREFIXES)})
            self.assertCountEqual(restore_jobs, expected_jobs, name)
        jobs = self.workflows["check.yml"]["jobs"]
        self.assertEqual(jobs["nextest"]["with"]["trusted-cache"],
                         "${{ needs.job-inputs.outputs.trusted-cache }}")
        inputs = self.workflows["reusable-rust-nextest.yml"]["on"]["workflow_call"]["inputs"]
        self.assertEqual(inputs["trusted-cache"]["default"], "false")
        build = next(step for step in jobs["container"]["steps"]
                     if step.get("name") == "Build runtime image (local only)")
        self.assertEqual(build["with"]["cache-from"],
                         "${{ steps.cache_scope.outputs.trusted-cache == 'true' "
                         "&& 'type=gha,scope=two-bot-runtime-amd64' || '' }}")

    def test_check_compiler_and_image_cache_writers_are_main_only(self):
        workflow = self.workflows["check.yml"]
        self.assertEqual(workflow["env"]["SCCACHE_GHA_RW_MODE"],
                         "${{ github.ref == 'refs/heads/main' && 'READ_WRITE' || 'READ_ONLY' }}")
        jobs = workflow["jobs"]
        for job_id in ("coverage-shard", "fuzz-compile"):
            job = jobs[job_id]
            self.assertNotIn("SCCACHE_GHA_RW_MODE", job.get("env", {}))
            for step in job["steps"]:
                self.assertNotIn("SCCACHE_GHA_RW_MODE", step.get("env", {}))
                if step.get("uses", "").startswith("mozilla-actions/sccache-action@"):
                    self.assertEqual(step["with"]["version"], "v0.18.0")
        build = next(step for step in jobs["container"]["steps"] if step.get("id") == "build")
        self.assertEqual(build["with"]["cache-to"],
                         "${{ github.event_name != 'pull_request'"
                         " && steps.cache_scope.outputs.trusted-cache == 'true'"
                         " && 'type=gha,mode=max,scope=two-bot-runtime-amd64' || '' }}")

    def test_vote_kick_fuzz_smoke_only_runs_by_dispatch(self):
        self.assertEqual(self.workflows["vote-kick-fuzz-smoke.yml"]["on"],
                         {"workflow_dispatch": ""})

    def test_cache_scope_decision_is_case_sensitive(self):
        cases = [
            ("pull_request", "main", "refs/pull/1/merge", "true"),
            ("pull_request", "Main", "refs/pull/1/merge", "false"),
            ("pull_request", "feature/x", "refs/pull/1/merge", "false"),
            ("push", "", "refs/heads/main", "true"),
            ("schedule", "", "refs/heads/main", "true"),
            ("workflow_dispatch", "", "refs/heads/Main", "false"),
            ("workflow_dispatch", "", "refs/heads/feature", "false"),
            ("merge_group", "", "refs/heads/gh-readonly-queue/main/pr-1", "false"),
        ]
        jobs = self.workflows["check.yml"]["jobs"]
        steps = [next(step for step in jobs[job]["steps"] if step.get("id") == "cache_scope")
                 for job in ("job-inputs", "container")]
        self.assertEqual(steps[0]["run"], steps[1]["run"])
        self.assertEqual(jobs["job-inputs"]["outputs"]["trusted-cache"],
                         "${{ steps.cache_scope.outputs.trusted-cache }}")
        for event, base, ref, want in cases:
            with self.subTest(event=event, base=base, ref=ref), \
                    tempfile.TemporaryDirectory() as scratch:
                output = Path(scratch) / "out"
                subprocess.run(["bash", "-c", steps[0]["run"]], check=True, env={
                    "PATH": os.defpath, "GITHUB_OUTPUT": str(output), "CACHE_EVENT": event,
                    "CACHE_BASE_REF": base, "CACHE_REF": ref})
                self.assertEqual(output.read_text(), f"trusted-cache={want}\n")

    def test_coverage_shard_caches_the_instrumented_build(self):
        # Each shard restores its own rust-cache entry and reports sccache
        # stats for the hit rate; the GitHub cache backend is ref-scoped by
        # the platform, so PR writes can never poison main's entries.
        job = self.workflows["check.yml"]["jobs"]["coverage-shard"]
        env = job.get("env", {})
        self.assertEqual(env.get("RUSTC_WRAPPER"), "sccache")
        # One cache-restore policy for every Rust lane (#2955): shared
        # entries are read only when the cache scope chain is main's.
        self.assertEqual(env.get("SCCACHE_GHA_ENABLED"), f"${{{{ {TRUSTED_CACHE_SCOPE} && 'true' || 'false' }}}}")
        start = next(
            step for step in job["steps"] if step.get("name") == "Start sccache")
        self.assertTrue(start.get("uses", "").startswith("mozilla-actions/sccache-action@"))
        stats = next(
            step for step in job["steps"]
            if step.get("name") == "sccache stats (advisory speed evidence)")
        self.assertIn("sccache --show-stats", stats.get("run", ""))

    def test_patch_coverage_fetches_the_pr_merge_parent_and_keeps_other_history(self):
        job = self.workflows["check.yml"]["jobs"]["patch-coverage"]
        checkout = job["steps"][0]
        self.assertTrue(checkout["uses"].startswith("actions/checkout@"))
        self.assertEqual(checkout["with"], {
            "persist-credentials": "false",
            "fetch-depth": "${{ github.event_name == 'pull_request' && 2 || 0 }}",
        })

    def test_patch_coverage_merge_unions_shards_and_gates(self):
        # The merge keeps the required `patch coverage` check name: it
        # downloads every shard report, unions them with strict N-of-N, and
        # applies the unchanged HARD 80%-of-added-lines bar. It runs whenever
        # Rust was selected and planning succeeded, even when a shard failed,
        # so a partial shard set fails here instead of reading as measured.
        job = self.workflows["check.yml"]["jobs"]["patch-coverage"]
        self.assertEqual(job.get("name"), "patch coverage")
        self.assertEqual(job.get("permissions"), {"contents": "read"})
        for needed in ("job-inputs", "coverage-plan", "coverage-shard"):
            self.assertIn(needed, job.get("needs", []))
        condition = job.get("if", "")
        self.assertIn("always()", condition)
        self.assertIn("!cancelled()", condition)
        self.assertIn("needs.job-inputs.outputs.rust != 'false'", condition)
        self.assertIn("needs.coverage-plan.result == 'success'", condition)
        # Download, union and gate only: no toolchain, container or database.
        self.assertNotIn("container", job)
        self.assertNotIn("services", job)
        text = str(job.get("steps", []))
        self.assertNotIn("rust-toolchain@", text)
        self.assertNotIn("cargo llvm-cov", text)
        download = next(
            step for step in job["steps"]
            if step.get("name") == "Download shard coverage reports")
        self.assertTrue(download.get("uses", "").startswith("actions/download-artifact@"))
        self.assertEqual(download["with"]["pattern"], "coverage-shard-*")
        self.assertEqual(download["with"]["merge-multiple"], "true")
        merge = next(
            step for step in job["steps"]
            if step.get("name") == "Merge coverage shards")
        self.assertEqual(
            merge.get("env", {}).get("EXPECTED_SHARDS"),
            "${{ needs.coverage-plan.outputs.expected-shards }}")
        self.assertEqual(merge["env"]["COVERAGE_SELECTOR"], "${{ toJSON(needs.job-inputs.outputs) }}")
        self.assertEqual(merge["env"]["COVERAGE_MATRIX"], "${{ needs.coverage-plan.outputs.matrix }}")
        self.assertIn("scripts/ci/merge-coverage-shards.py", merge["run"])
        self.assertIn("--artifact-dir coverage-shards", merge["run"])
        self.assertIn('--expected-shards "$EXPECTED_SHARDS"', merge["run"])
        self.assertIn("--source-root /__w/two-bot-next/two-bot-next",
                      " ".join(shell_logical_lines(merge["run"])))
        gate = next(
            step for step in job["steps"]
            if step.get("name") == "Patch coverage (HARD, 80% of added lines)"
        )
        expected_base = "${{ github.event.merge_group.base_sha || (github.event.pull_request && format('{0}^1', github.sha)) || github.event.before || 'origin/main' }}"
        self.assertEqual(gate["env"]["QUALITY_BASE"], expected_base)
        self.assertEqual(gate["env"]["QUALITY_HEAD"], "${{ github.sha }}")
        self.assertIn("scripts/ci/check-patch-coverage.py", gate["run"])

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

    def test_consumer_checks_survive_unexpected_job_inventory(self):
        import copy
        for filename, consumer, check in (
                ("voice-synthetic.yml", "synthetic", voice_synthetic_errors),
                ("help-embed-synthetic.yml", "help-embed-smoke", help_embed_synthetic_errors)):
            for field, value, diagnostic in (
                    ("environment", "staging", "voice-synthetic Environment"),
                    ("permissions", {"contents": "write"}, "contents:read only"),
                    ("timeout-minutes", "99", "timeout must stay")):
                with self.subTest(filename=filename, field=field):
                    changed = copy.deepcopy(self.workflows[filename])
                    changed["jobs"]["unexpected"] = {}
                    changed["jobs"][consumer][field] = value
                    errors = check(changed)
                    self.assertTrue(any("jobs must be exactly" in error for error in errors), errors)
                    self.assertTrue(any(diagnostic in error for error in errors), errors)

    def test_reusable_staging_consumers_pin_the_independent_full_window(self):
        import copy
        for file_name, consumer, check in (
                ("voice-synthetic.yml", "synthetic", voice_synthetic_errors),
                ("help-embed-synthetic.yml", "help-embed-smoke", help_embed_synthetic_errors)):
            workflow = self.workflows[file_name]
            self.assertEqual(check(workflow), [], file_name)
            window = lambda w: w["jobs"]["staging-window"]
            release = lambda w: w["jobs"]["staging-use-release"]
            mutations = {
                "group is canonical when called": lambda w: w["concurrency"].update({"group": "staging-lifecycle"}),
                "group is a bare consumer name": lambda w: w["concurrency"].update({"group": file_name}),
                "group cancels": lambda w: w["concurrency"].update({"cancel-in-progress": "true"}),
                "group uses run attempt": lambda w: w["concurrency"].update(
                    {"group": w["concurrency"]["group"].replace("github.run_id", "github.run_attempt")}),
                "input optional": lambda w: w["on"]["workflow_call"]["inputs"]["staging_use_sha"].update(
                    {"required": "false"}),
                "input dropped": lambda w: w["on"]["workflow_call"]["inputs"].pop("staging_use_deployment"),
                "dispatch carries the grant": lambda w: w["on"].__setitem__(
                    "workflow_dispatch", {"inputs": {"staging_use_expires_at": {"type": "string"}}}),
                "extra secret": lambda w: w["on"]["workflow_call"]["secrets"].update(
                    {"UNREVIEWED_CONTROL_TOKEN": {"required": "false"}}),
                "control declaration missing": lambda w: w["on"]["workflow_call"]["secrets"].pop(
                    "STAGING_OWNERSHIP_CONTROL_TOKEN"),
                "control declaration optional": lambda w: w["on"]["workflow_call"]["secrets"][
                    "STAGING_OWNERSHIP_CONTROL_TOKEN"].update({"required": "false"}),
                "window job dropped": lambda w: w["jobs"].pop("staging-window"),
                "release job dropped": lambda w: w["jobs"].pop("staging-use-release"),
                "extra job": lambda w: w["jobs"].__setitem__("extra", {}),
                "window not main-only": lambda w: window(w).pop("if"),
                "window wrong environment": lambda w: window(w).update({"environment": "voice-synthetic"}),
                "window writes": lambda w: window(w).update({"permissions": {"contents": "write"}}),
                "window timeout": lambda w: window(w).update({"timeout-minutes": "30"}),
                "window runner": lambda w: window(w).update({"runs-on": "ubuntu-latest-16-cores"}),
                "window tolerated": lambda w: window(w).update({"continue-on-error": "true"}),
                "window unpinned checkout": lambda w: window(w)["steps"][0].update({"uses": "actions/checkout@v4"}),
                "window persists credentials": lambda w: window(w)["steps"][0]["with"].update(
                    {"persist-credentials": "true"}),
                "window node version": lambda w: window(w)["steps"][1]["with"].update({"node-version": "24"}),
                "ready always": lambda w: window(w)["steps"][3].pop("if"),
                "ready on standalone": lambda w: window(w)["steps"][3].update(
                    {"if": "inputs.staging_use_expires_at == ''"}),
                "ready unbound sha": lambda w: window(w)["steps"][3]["env"].update({"STAGING_USE_SHA": "${{ github.sha }}"}),
                "ready wrong token": lambda w: window(w)["steps"][3]["env"].update(
                    {"OWNERSHIP_CONTROL_TOKEN": "${{ secrets.TWO_VOICE_SYNTHETIC_BOT_TOKEN }}"}),
                "ready tolerated": lambda w: window(w)["steps"][3].update({"continue-on-error": "true"}),
                "ready acquires": lambda w: window(w)["steps"][3].update(
                    {"run": "node wrangler/scripts/staging-use.mjs acquire"}),
                "begin always": lambda w: window(w)["steps"][2].pop("if"),
                "begin on inherited": lambda w: window(w)["steps"][2].update(
                    {"if": "inputs.staging_use_expires_at != ''"}),
                "begin long window": lambda w: window(w)["steps"][2]["env"].update({"STAGING_USE_MINUTES": "360"}),
                "begin tolerated": lambda w: window(w)["steps"][2].update({"continue-on-error": "true"}),
                "start receipt not always uploaded": lambda w: window(w)["steps"][4].pop("if"),
                "start receipt short retention": lambda w: window(w)["steps"][4]["with"].update(
                    {"retention-days": "1"}),
                "start receipt may be missing": lambda w: window(w)["steps"][4]["with"].update(
                    {"if-no-files-found": "ignore"}),
                "stop receipt not always uploaded": lambda w: release(w)["steps"][3].pop("if"),
                "stop receipt wrong path": lambda w: release(w)["steps"][3]["with"].update(
                    {"path": "${{ runner.temp }}/staging-use.jsonl"}),
                "finish unguarded": lambda w: release(w)["steps"][2].pop("if"),
                "finish shares the start receipt": lambda w: release(w)["steps"][2]["env"].update(
                    {"STAGING_USE_RECEIPT": "${{ runner.temp }}/staging-use.jsonl"}),
                "window output dropped": lambda w: window(w).pop("outputs"),
                "window output from inputs": lambda w: window(w)["outputs"].update(
                    {next(iter(window(w)["outputs"])): "${{ inputs.staging_use_expires_at }}"}),
                "consumer not waiting for window": lambda w: w["jobs"][consumer].pop("needs"),
                "consumer waits for release": lambda w: w["jobs"][consumer].update({"needs": "staging-use-release"}),
                "consumer re-holds the lock": lambda w: w["jobs"][consumer].update(
                    {"concurrency": {"group": "staging-lifecycle", "cancel-in-progress": "false"}}),
                "consumer holds the control credential": lambda w: w["jobs"][consumer]["steps"][-2]["env"].update(
                    {"OWNERSHIP_CONTROL_TOKEN": "${{ secrets.STAGING_OWNERSHIP_CONTROL_TOKEN }}"}),
                "release not main-only": lambda w: release(w).update(
                    {"if": release(w)["if"].replace("github.ref == 'refs/heads/main' && ", "")}),
                "release not always": lambda w: release(w).update(
                    {"if": release(w)["if"].replace("always() && ", "")}),
                "release runs inherited": lambda w: release(w).update(
                    {"if": release(w)["if"].replace("inputs.staging_use_expires_at == ''",
                                                    "inputs.staging_use_expires_at != ''")}),
                "release ignores output": lambda w: release(w).update(
                    {"if": " && ".join(release(w)["if"].split(" && ")[:3])}),
                "release not waiting for consumer": lambda w: release(w).update({"needs": ["staging-window"]}),
                "release wrong environment": lambda w: release(w).update({"environment": "voice-synthetic"}),
                "release tolerated": lambda w: release(w).update({"continue-on-error": "true"}),
                "release step tolerated": lambda w: release(w)["steps"][2].update({"continue-on-error": "true"}),
                "release touches caller grant": lambda w: release(w)["steps"][2]["env"].update(
                    {"STAGING_USE_EXPIRES_AT": "${{ inputs.staging_use_expires_at }}"}),
                "release releases instead of finishing": lambda w: release(w)["steps"][2].update(
                    {"run": "node wrangler/scripts/staging-use.mjs release"}),
                "release runner": lambda w: release(w).update({"runs-on": "ubuntu-latest-16-cores"}),
            }
            for label, mutate in mutations.items():
                changed = copy.deepcopy(workflow)
                try:
                    mutate(changed)
                except (KeyError, IndexError, TypeError, StopIteration):
                    self.fail(f"{file_name}: mutation {label!r} did not apply")
                with self.subTest(file=file_name, mutation=label):
                    self.assertNotEqual(check(changed), [])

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

    def test_staging_automod_preview_requires_protected_opt_in(self):
        name = "staging-automod-preview.yml"
        self.assertEqual(workflow_policy_errors(self.workflows), [])
        for keys, change in (
                (("on",), {"workflow_call": ""}),
                (("on", "workflow_dispatch", "inputs", "rehearse"), {"default": "true"}),
                (("concurrency",), {"group": "automod-only"}),
                (("jobs", "dry-run"), {"if": "true"}),
                (("jobs", "dry-run", "permissions"), {"actions": "read"}),
                (("jobs", "dry-run", "permissions"), {"id-token": "read"}),
                (("jobs", "dry-run", "steps", 2), {"run": "node wrangler/scripts/staging-use-pipeline.mjs finish"}),
                (("jobs", "dry-run", "steps", 3), {
                    "env": {"OWNERSHIP_CONTROL_TOKEN": "${{ secrets.OWNERSHIP_CONTROL_TOKEN }}"}}),
                (("jobs", "dry-run", "steps", 4), {
                    "env": {"OWNERSHIP_CONTROL_TOKEN": "${{ secrets.OWNERSHIP_CONTROL_TOKEN }}"}}),
                (("jobs", "dry-run", "steps", 5), {"env": {"STAGING_AUTOMOD_REHEARSAL": "true"}}),
                (("jobs", "dry-run", "steps", 5, "env"), {
                    "OWNERSHIP_CONTROL_TOKEN": "${{ secrets.PRODUCTION_OWNERSHIP_CONTROL_TOKEN }}"}),
                (("jobs", "dry-run", "steps", 5, "env"), {
                    "STAGING_WORKER_URL": "${{ vars.STAGING_WORKER_URL }}"}),
                (("jobs", "dry-run", "steps", 4), {
                    "env": {"OWNERSHIP_CONTROL_TOKEN": "${{ secrets.STAGING_OWNERSHIP_CONTROL_TOKEN }}"}})):
            with self.subTest(keys=keys, change=change):
                workflows = deepcopy(self.workflows)
                node = workflows[name]
                for key in keys:
                    node = node[key]
                node.update(change)
                self.assertIn(f"{name}: expected the default-off protected staging dispatch",
                              workflow_policy_errors(workflows))
        workflows = deepcopy(self.workflows)
        workflows["check.yml"]["jobs"]["worker"] = {"uses": f"./.github/workflows/{name}"}
        self.assertIn("check.yml:worker: deployment/probe alternative outside approved deploy workflows",
                      workflow_policy_errors(workflows))

        workflows = deepcopy(self.workflows)
        lock = workflows[name]["concurrency"]
        lock["group"] = lock["group"].replace("staging-automod-refused-{0}-{1}", PRE_REAPER_QUEUE)
        self.assertIn(f"{name}: the PRE sweep queue must remain exclusive", staging_pre_reaper_errors(workflows))

    def test_reviewed_staging_authorize_checkout(self):
        workflow = self.workflows["staging-migrate-reviewed.yml"]
        checkout = workflow["jobs"]["authorize"]["steps"][0]
        self.assertEqual(checkout["with"], {
            "ref": "${{ github.sha }}",
            "persist-credentials": "false",
            "fetch-depth": "0",
            "sparse-checkout": "scripts\n.github/staging-apply\n",
        })
        self.assertEqual(reviewed_migrate_errors(workflow), [])
        for key, value in (
                ("fetch-depth", "1"),
                ("sparse-checkout", "scripts\n"),
                ("sparse-checkout", ".github/staging-apply\n"),
                ("sparse-checkout", "scripts\n.github/staging-apply\ndocs\n")):
            with self.subTest(key=key, value=value):
                changed = deepcopy(workflow)
                changed["jobs"]["authorize"]["steps"][0]["with"][key] = value
                self.assertEqual(reviewed_migrate_errors(changed),
                                 ["reviewed staging migration workflow contract changed"])

    def test_staging_pre_reaper_is_dormant(self):
        self.assertEqual(staging_pre_reaper_errors(self.workflows), [])
        for keys, change in (
                (("on",), {"schedule": [{"cron": "17 * * * *"}]}),
                (("on",), {"workflow_dispatch": ""}),
                (("jobs", "sweep"), {"if": "github.ref == 'refs/heads/main'"}),
                (("jobs", "sweep", "environment"), {"name": "production"}),
                (("jobs", "sweep", "permissions"), {"issues": "write"}),
                (("jobs", "sweep", "concurrency"), {"cancel-in-progress": "true"}),
                (("jobs", "sweep", "concurrency"), {"queue": "single"}),
                (("jobs", "sweep", "steps", 1), {"continue-on-error": "true"}),
                (("jobs", "sweep", "steps", 1), {"env": {"TOKEN": "${{ secrets.PROVIDER_TOKEN }}"}}),
                (("jobs", "sweep", "steps", 2), {"run": 'echo "$PROVIDER_RESPONSE"'})):
            with self.subTest(keys=keys, change=change):
                workflows = deepcopy(self.workflows)
                node = workflows[PRE_REAPER]
                for key in keys:
                    node = node[key]
                node.update(change)
                self.assertTrue(staging_pre_reaper_errors(workflows))

        workflows = deepcopy(self.workflows)
        workflows["check.yml"]["jobs"]["worker"] = {"uses": f"./.github/workflows/{PRE_REAPER}"}
        self.assertIn("check.yml: the PRE reaper must remain unwired", staging_pre_reaper_errors(workflows))

        workflows = deepcopy(self.workflows)
        for group in (
            "STAGING-PRE-REAPER",
            " staging-pre-reaper ",
            "${{ format('staging-{0}-reaper', 'pre') }}",
            "staging-pre-${{ vars.CLEANUP_SUFFIX }}",
        ):
            with self.subTest(group=group):
                workflows["check.yml"]["concurrency"] = {"group": group}
                self.assertIn("check.yml: the PRE sweep queue must remain exclusive",
                              staging_pre_reaper_errors(workflows))

    def test_staging_deploy_holds_the_full_window_and_releases_after_every_consumer(self):
        import copy
        staging = self.workflows["deploy-staging.yml"]
        self.assertEqual(staging_full_window_errors(staging), [])
        job = lambda w, name: w["jobs"][name]
        mutations = {
            "rollback uses deployed checkout": lambda w: next(s for s in job(w, "deploy")["steps"]
                if s.get("id") == "auto_rollback").update({"run":
                    "python3 ../scripts/worker_container_rollback.py rollback"}),
            "rollback expiry missing": lambda w: next(s for s in job(w, "deploy")["steps"]
                if s.get("id") == "auto_rollback")["env"].pop("STAGING_USE_EXPIRES_AT"),
            "rollback expiry replaced": lambda w: next(s for s in job(w, "deploy")["steps"]
                if s.get("id") == "auto_rollback")["env"].update({"STAGING_USE_EXPIRES_AT": "360"}),
            "legacy group": lambda w: w["concurrency"].update({"group": "deploy-staging"}),
            "cancelling": lambda w: w["concurrency"].update({"cancel-in-progress": "true"}),
            "deploy re-holds": lambda w: job(w, "deploy").update(
                {"concurrency": {"group": "staging-lifecycle", "cancel-in-progress": "false"}}),
            "caller re-holds": lambda w: job(w, "voice-synthetic").update(
                {"concurrency": {"group": "staging-lifecycle", "cancel-in-progress": "false"}}),
            "voice grant from literal": lambda w: job(w, "voice-synthetic")["with"].update(
                {"staging_use_expires_at": "1"}),
            "help grant from sha": lambda w: job(w, "help-embed-synthetic")["with"].update(
                {"staging_use_sha": "${{ github.sha }}"}),
            "help grant undeclared output": lambda w: job(w, "help-embed-synthetic")["with"].update(
                {"staging_use_deployment": "${{ needs.deploy.outputs.undeclared }}"}),
            "both callers use wrong output": lambda w: [job(w, name)["with"].update(
                {"staging_use_sha": "${{ needs.deploy.outputs.staging_use_deployment }}"})
                for name in ("voice-synthetic", "help-embed-synthetic")],
            "declared output detached from window": lambda w: job(w, "deploy")["outputs"].update(
                {"staging_use_sha": "${{ github.sha }}"}),
            "voice grant dropped": lambda w: job(w, "voice-synthetic")["with"].pop("staging_use_deployment"),
            "voice marker missing": lambda w: job(w, "voice-synthetic")["with"].pop("deploy_staging_call"),
            "help marker false": lambda w: job(w, "help-embed-synthetic")["with"].update(
                {"deploy_staging_call": "false"}),
            "release dropped": lambda w: w["jobs"].pop("staging-use-release"),
            "release not always": lambda w: job(w, "staging-use-release").update({"if": "success()"}),
            "release or-always": lambda w: job(w, "staging-use-release").update({"if": "always() || true"}),
            "release accepts empty expiry": lambda w: job(w, "staging-use-release").update({"if": "always()"}),
            "release skips certify": lambda w: job(w, "staging-use-release").update(
                {"needs": [n for n in job(w, "staging-use-release")["needs"] if n != "certify-promotion"]}),
            "release skips a consumer": lambda w: job(w, "staging-use-release").update(
                {"needs": [n for n in job(w, "staging-use-release")["needs"] if n != "help-embed-synthetic"]}),
            "release skips user flow": lambda w: job(w, "staging-use-release").update(
                {"needs": [n for n in job(w, "staging-use-release")["needs"] if n != "user-flow-synthetic"]}),
            "release skips history guard": lambda w: job(w, "staging-use-release").update(
                {"needs": [n for n in job(w, "staging-use-release")["needs"] if n != "pinned-history-guard"]}),
            "release wrong environment": lambda w: job(w, "staging-use-release").update({"environment": "production"}),
            "release job changes working directory": lambda w: job(w, "staging-use-release").update(
                {"defaults": {"run": {"working-directory": "wrangler"}}}),
            "release inherits a different working directory": lambda w: w.update(
                {"defaults": {"run": {"working-directory": "wrangler"}}}),
            "release job adds shared environment": lambda w: job(w, "staging-use-release").update(
                {"env": {"FIXTURE_FLAG": "1"}}),
            "release inherits workflow environment": lambda w: w.update({"env": {"FIXTURE_FLAG": "1"}}),
            "release changes runtime image": lambda w: job(w, "staging-use-release").update(
                {"container": "fixture.invalid/staging:fixture"}),
            "release adds a service": lambda w: job(w, "staging-use-release").update(
                {"services": {"fixture": {"image": "fixture.invalid/staging:fixture"}}}),
            "release adds an action before cleanup": lambda w: job(w, "staging-use-release")["steps"].insert(
                2, {"uses": "fixture/extra-action@" + "a" * 40}),
            "release tolerated": lambda w: job(w, "staging-use-release").update({"continue-on-error": "true"}),
            "release no client": lambda w: next(step for step in job(w, "staging-use-release")["steps"]
                                                if step.get("run") == "node wrangler/scripts/staging-use-pipeline.mjs finish").update({"run": "true"}),
            "release uses a foreign expiry": lambda w: next(step for step in job(w, "staging-use-release")["steps"]
                if step.get("run") == "node wrangler/scripts/staging-use-pipeline.mjs finish")["env"].update(
                    {"STAGING_USE_EXPIRES_AT": "${{ inputs.staging_use_expires_at }}"}),
        }
        for label, mutate in mutations.items():
            changed = copy.deepcopy(staging)
            try:
                mutate(changed)
            except (KeyError, IndexError, TypeError, StopIteration):
                self.fail(f"mutation {label!r} did not apply")
            with self.subTest(mutation=label):
                self.assertTrue(staging_full_window_errors(changed))

    def test_staging_deploy_release_pins_checkout_scope_and_provenance(self):
        staging = self.workflows["deploy-staging.yml"]
        checkout = staging["jobs"]["staging-use-release"]["steps"][0]["with"]
        scope = checkout["sparse-checkout"].splitlines(keepends=True)
        overrides = [
            {"sparse-checkout": "wrangler/scripts\n"},
            {"sparse-checkout-cone-mode": "true"},
            {"ref": "${{ inputs.sha }}"},
            {"repository": "fixture/other"},
            {"path": "other-checkout"},
            {"filter": "tree:0"},
            {"persist-credentials": "true"},
            {"fetch-depth": "0"},
            *({"sparse-checkout": "".join(scope[:index] + scope[index + 1:])}
              for index in range(len(scope))),
        ]
        full = {key: value for key, value in checkout.items() if not key.startswith("sparse-checkout")}
        for options in [full, *({**checkout, **override} for override in overrides)]:
            with self.subTest(options=options):
                changed = deepcopy(staging)
                changed["jobs"]["staging-use-release"]["steps"][0]["with"] = options
                self.assertTrue(staging_full_window_errors(changed))

    def test_staging_deploy_release_runs_from_scoped_checkout(self):
        staging = self.workflows["deploy-staging.yml"]
        self.assertEqual(staging_full_window_errors(staging), [])
        checkout, _, finish, _ = staging["jobs"]["staging-use-release"]["steps"]
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            worktree = root / "checkout"
            for pattern in checkout["with"]["sparse-checkout"].splitlines():
                path = pattern.removeprefix("/")
                target = worktree / path
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes((ROOT / path).read_bytes())
            receipt = root / "staging-use-release.jsonl"
            # The CLI must load all its imports and fail before making a request.
            env = {
                "PATH": os.environ.get("PATH", os.defpath),
                "GITHUB_RUN_ID": "123",
                "GITHUB_RUN_ATTEMPT": "1",
                "STAGING_USE_EXPIRES_AT": "1700000300000",
                "STAGING_USE_RECEIPT": str(receipt),
            }
            result = subprocess.run(shlex.split(finish["run"]), cwd=worktree, capture_output=True,
                                    text=True, check=False, timeout=5, env=env)
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertEqual(result.stderr, "staging_origin_invalid\n")
            self.assertEqual(result.stdout, receipt.read_text())
            rows = [json.loads(line) for line in result.stdout.splitlines()]
            self.assertEqual([(row["action"], row.get("code")) for row in rows],
                             [("attempt", None), ("failed", "staging_origin_invalid")])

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

    def test_staging_deploy_gates_on_the_voice_synthetic(self):
        job = self.workflows["deploy-staging.yml"]["jobs"]["voice-synthetic"]
        self.assertEqual(job.get("needs"), "deploy")
        self.assertEqual(job.get("uses"), "./.github/workflows/voice-synthetic.yml")
        self.assertNotIn("if", job)
        # An environment secret is empty in a called workflow unless the caller
        # passes it; pass exactly the two token names, never `inherit`.
        self.assertEqual(
            job.get("secrets"),
            {"TWO_VOICE_SYNTHETIC_BOT_TOKEN": "${{ secrets.TWO_VOICE_SYNTHETIC_BOT_TOKEN }}",
             "STAGING_OWNERSHIP_CONTROL_TOKEN": "${{ secrets.STAGING_OWNERSHIP_CONTROL_TOKEN }}"},
        )

    def test_help_embed_synthetic_shape_is_pinned_and_mutations_fail(self):
        import copy
        synthetic = self.workflows["help-embed-synthetic.yml"]
        self.assertEqual(help_embed_synthetic_errors(synthetic), [])
        steps = lambda w: w["jobs"]["help-embed-smoke"]["steps"]
        for mutate in (
            lambda w: w["jobs"]["help-embed-smoke"].pop("if"),
            lambda w: w["jobs"]["help-embed-smoke"].__setitem__("environment", "staging"),
            lambda w: w["on"].__setitem__("push", None),
            lambda w: steps(w).insert(0, steps(w).pop(1)),
            lambda w: steps(w)[0].update({"continue-on-error": "true"}),
            lambda w: steps(w)[1].pop("if"),
            lambda w: steps(w)[1]["with"].update(ref="refs/heads/main"),
            lambda w: w["jobs"]["help-embed-smoke"]["steps"][4].__setitem__("run", "wrangler deploy"),
            lambda w: w["jobs"]["help-embed-smoke"]["steps"][0].__setitem__("env", {"T": "${{ secrets.TWO_VOICE_SYNTHETIC_BOT_TOKEN }}"}),
            lambda w: w["jobs"]["help-embed-smoke"]["steps"][3].__setitem__("run", "echo {} > payloads.json"),
            lambda w: w["jobs"]["help-embed-smoke"]["steps"][4].__setitem__(
                "run", w["jobs"]["help-embed-smoke"]["steps"][4]["run"].replace('"$status" = 3', '"$status" = 9')),
            lambda w: w["jobs"]["help-embed-smoke"]["steps"][2].pop("if"),
            lambda w: w["jobs"]["help-embed-smoke"]["steps"][2]["env"].__setitem__("RUST_TOOLCHAIN", "1.0.0"),
            lambda w: w["jobs"]["help-embed-smoke"]["steps"][0]["env"].__setitem__(
                "HAS_TOKEN", "${{ secrets.TWO_VOICE_SYNTHETIC_BOT_TOKEN }}"),
        ):
            changed = copy.deepcopy(synthetic)
            mutate(changed)
            self.assertNotEqual(help_embed_synthetic_errors(changed), [])

    def test_help_embed_artifact_carries_the_synthetic_builder_output(self):
        steps = self.workflows["help-embed-synthetic.yml"]["jobs"]["help-embed-smoke"]["steps"]
        self.assertIn(
            'cp "$RUNNER_TEMP/help-embed-payloads.json" '
            '"help-embed-synthetic-$GITHUB_RUN_ID-rendered.json"',
            steps[3]["run"],
        )
        self.assertEqual(steps[-1]["if"], "always()")
        self.assertEqual(steps[-1]["with"]["if-no-files-found"], "ignore")
        self.assertEqual(steps[-1]["with"]["path"], "help-embed-synthetic-${{ github.run_id }}-*.json")

    def test_help_prepared_profile_and_consumer_diagnostics(self):
        import copy
        workflow = self.workflows["help-embed-synthetic.yml"]
        consumer = lambda w: w["jobs"]["help-embed-smoke"]
        mutations = (
            (lambda w: w["on"]["workflow_call"]["inputs"]["deploy_staging_call"].update(default="true"), "call-mode profile"),
            (lambda w: w["jobs"]["staging-window"].update({"if": "github.ref == 'refs/heads/main'"}), "attempt guard"),
            (lambda w: w["jobs"]["rerun-refusal"].update(environment="staging"), "terminal failure sentinel"),
            (lambda w: w["jobs"]["rerun-refusal"]["steps"][0].update(run="exit 0"), "terminal failure sentinel"),
            (lambda w: w["jobs"]["rerun-refusal"]["needs"].remove("help-embed-smoke"), "terminal failure sentinel"),
            (lambda w: consumer(w).update(environment="staging"), "must read only the voice-synthetic Environment"),
            (lambda w: consumer(w).update(permissions={"contents": "write"}), "must keep contents:read only"),
            (lambda w: consumer(w).update({"timeout-minutes": "30"}), "timeout must stay 25 minutes"),
            (lambda w: consumer(w)["steps"][0].update(env={"TOKEN": "${{ secrets.TWO_VOICE_SYNTHETIC_BOT_TOKEN }}"}), "only the smoke step may hold a secret"),
            (lambda w: consumer(w)["steps"][4].update(run="wrangler deploy"), "one smoke step of the reviewed script"),
        )
        for mutate, diagnostic in mutations:
            changed = copy.deepcopy(workflow)
            mutate(changed)
            with self.subTest(diagnostic=diagnostic):
                self.assertTrue(any(diagnostic in error for error in help_embed_synthetic_errors(changed)))

    def test_staging_deploy_gates_on_the_help_embed_synthetic(self):
        staging = self.workflows["deploy-staging.yml"]
        job = staging["jobs"]["help-embed-synthetic"]
        self.assertEqual(job.get("needs"), "deploy")
        self.assertEqual(job.get("uses"), "./.github/workflows/help-embed-synthetic.yml")
        self.assertNotIn("if", job)
        # An environment secret is empty in a called workflow unless the caller
        # passes it; pass exactly the two token names, never `inherit`.
        self.assertEqual(
            job.get("secrets"),
            {"TWO_VOICE_SYNTHETIC_BOT_TOKEN": "${{ secrets.TWO_VOICE_SYNTHETIC_BOT_TOKEN }}",
             "STAGING_OWNERSHIP_CONTROL_TOKEN": "${{ secrets.STAGING_OWNERSHIP_CONTROL_TOKEN }}"},
        )
        needs = staging["jobs"]["certify-promotion"]["needs"]
        needs = [needs] if isinstance(needs, str) else needs
        self.assertIn("help-embed-synthetic", needs)

    def test_help_embed_smoke_offline_suite_runs_in_ci(self):
        # The parent `scripts/` directory has no blanket discovery; the
        # offline suite must be invoked explicitly or PR checks stay green
        # when the read-back assertions regress.
        worker_steps = self.workflows["check.yml"]["jobs"]["worker"]["steps"]
        covering = [s for s in worker_steps
                    if "test_staging_help_embed_smoke.py" in str(s.get("run") or "")]
        self.assertEqual(len(covering), 1,
                         "check.yml worker must run the help embed smoke suite exactly once")

    def test_schema_gate_shape_is_pinned_and_mutations_fail(self):
        import copy
        staging = self.workflows["deploy-staging.yml"]
        self.assertEqual(schema_gate_errors(staging), [])
        for mutate in (
            lambda w: w["jobs"]["schema-gate"].__setitem__("environment", "staging-migrate-apply"),
            lambda w: w["jobs"]["schema-gate"].__setitem__("if", "github.ref == 'refs/heads/main'"),
            lambda w: w["jobs"]["schema-gate"].__setitem__("needs", "deploy"),
            lambda w: w["jobs"]["schema-gate"].pop("needs"),
            lambda w: w["jobs"]["deploy"].pop("needs"),
            lambda w: w["jobs"]["schema-gate"]["steps"][3].__setitem__("run", "wrangler deploy"),
            lambda w: w["jobs"]["schema-gate"]["steps"][3].get("env", {}).__setitem__(
                "LEAK", "${{ secrets.TWO_BOT_STAGING_MIGRATOR_DATABASE_URL }}"),
        ):
            changed = copy.deepcopy(staging)
            mutate(changed)
            self.assertNotEqual(schema_gate_errors(changed), [])

    def test_staging_deploy_needs_schema_gate(self):
        staging = self.workflows["deploy-staging.yml"]
        self.assertEqual(schema_gate_errors(staging), [])
        deploy, gate = staging["jobs"]["deploy"], staging["jobs"]["schema-gate"]
        self.assertIn("schema-gate", [deploy["needs"]] if isinstance(deploy["needs"], str) else deploy["needs"])
        self.assertEqual(gate.get("environment"), "staging-migrate-plan")
        self.assertNotIn("if", gate)
        self.assertEqual(gate.get("needs"), "soak-hold")
        # The chain stays ordered: hold first, gates second, deploy third, synthetic last.
        self.assertEqual(staging["jobs"]["voice-synthetic"].get("needs"), "deploy")

    def test_roles_gate_shape_is_pinned_and_mutations_fail(self):
        import copy
        staging = self.workflows["deploy-staging.yml"]
        self.assertEqual(roles_gate_errors(staging), [])
        for mutate in (
            lambda w: w["jobs"]["roles-gate"].__setitem__("environment", "staging-migrate-apply"),
            lambda w: w["jobs"]["roles-gate"].__setitem__("if", "github.ref == 'refs/heads/main'"),
            lambda w: w["jobs"]["roles-gate"].__setitem__("needs", "deploy"),
            lambda w: w["jobs"]["roles-gate"].pop("needs"),
            lambda w: w["jobs"]["deploy"].pop("needs"),
            lambda w: w["jobs"]["roles-gate"]["steps"][3].__setitem__("run", "wrangler deploy"),
            lambda w: w["jobs"]["roles-gate"]["steps"][3].get("env", {}).__setitem__(
                "LEAK", "${{ secrets.TWO_BOT_STAGING_MIGRATOR_DATABASE_URL }}"),
            lambda w: w["jobs"]["roles-gate"]["steps"][3].__setitem__("if", "${{ false }}"),
            lambda w: w["jobs"]["roles-gate"].__setitem__("if", "${{ false }}"),
            lambda w: w["jobs"]["roles-gate"]["steps"][3].__setitem__("continue-on-error", True),
            lambda w: w["jobs"]["roles-gate"].__setitem__("continue-on-error", True),
            lambda w: w["jobs"]["roles-gate"]["steps"][3].__setitem__(
                "run", w["jobs"]["roles-gate"]["steps"][3]["run"] + " || true"),
        ):
            changed = copy.deepcopy(staging)
            mutate(changed)
            self.assertNotEqual(roles_gate_errors(changed), [])

    def test_staging_deploy_needs_roles_gate(self):
        staging = self.workflows["deploy-staging.yml"]
        self.assertEqual(roles_gate_errors(staging), [])
        deploy, gate = staging["jobs"]["deploy"], staging["jobs"]["roles-gate"]
        needs = [deploy["needs"]] if isinstance(deploy["needs"], str) else deploy["needs"]
        self.assertIn("schema-gate", needs)
        self.assertIn("roles-gate", needs)
        self.assertEqual(gate.get("environment"), "staging-migrate-plan")
        self.assertNotIn("if", gate)
        self.assertEqual(gate.get("needs"), "soak-hold")
        # The chain stays ordered: hold first, gates second, deploy third, synthetic last.
        self.assertEqual(staging["jobs"]["voice-synthetic"].get("needs"), "deploy")

    def test_staging_ownership_preflight_guards_the_wrangler_deploy(self):
        steps = self.workflows["deploy-staging.yml"]["jobs"]["deploy"]["steps"]
        command = "node ../tooling/wrangler/scripts/ownership-control.mjs deployment-preflight"
        preflights = [i for i, step in enumerate(steps) if step.get("run", "").strip() == command]
        self.assertEqual(len(preflights), 1)
        deploy = next(i for i, step in enumerate(steps) if step.get("id") == "deploy")
        self.assertLess(preflights[0], deploy)
        self.assertEqual(steps[preflights[0]].get("if"), "${{ !inputs.release_fence }}")
        self.assertFalse(steps[preflights[0]].get("continue-on-error", False))
        self.assertNotIn("if", steps[deploy])
        labels = [step.get("id") or step.get("name") for step in steps]
        names = ["snapshot", "Check the stopped recovery predecessor and pin the approved target", "deploy",
                 "Prove the serving Worker database before ownership or startup", "takeover", "use"]
        self.assertEqual([name for name in labels if name in names], names)
        self.assertNotIn("continue-on-error", steps[labels.index(names[3])])
        exclude = steps[labels.index("Keep the bootstrap baseline out of staging qualification")]
        self.assertEqual(exclude["if"], "${{ inputs.recovery_mode == 'bootstrap' }}")
        self.assertIn("exit 1", exclude["run"])

    def test_staging_takeover_fence_hint_is_scoped_to_the_fenced_refusal(self):
        # Execute the actual workflow shell with a stub control client. This
        # catches swapped case bodies as well as an unscoped fence hint.
        import os
        import subprocess
        import tempfile

        steps = self.workflows["deploy-staging.yml"]["jobs"]["deploy"]["steps"]
        takeover = next(step for step in steps if step.get("id") == "takeover")
        run = takeover["run"]
        self.assertIn("deployment-takeover", run)
        self.assertIn("Singleton is intentionally fenced or uninitialized", run)
        self.assertIn("Staging singleton fenced", run)
        self.assertIn("not a fence refusal", run)
        with tempfile.TemporaryDirectory() as temp_dir:
            temp = Path(temp_dir)
            rollout_dir = temp / "rollout"
            rollout_dir.mkdir()
            (rollout_dir / "receipt.json").write_text('{"worker_version":"test-version"}', encoding="utf-8")
            bin_dir = temp / "bin"
            bin_dir.mkdir()
            node = bin_dir / "node"
            node.write_text('#!/bin/sh\nprintf \'%s\\n\' "$MOCK_CONTROL_OUTPUT"\nexit "${MOCK_CONTROL_EXIT:-1}"\n', encoding="utf-8")
            node.chmod(0o755)
            bash_env = temp / "bash-env"
            bash_env.write_text(f'export PATH="{bin_dir}:$PATH"\n', encoding="utf-8")
            base_env = dict(os.environ, ROLLOUT_DIR=str(rollout_dir),
                            PATH=f"{bin_dir}:{os.environ.get('PATH', '')}", BASH_ENV=str(bash_env))
            shell = run
            cases = (
                ("Singleton is intentionally fenced or uninitialized; explicit staging release required",
                 "Staging singleton fenced", True, 1),
                ("HTTP 401 Unauthorized", "Staging ownership takeover failed (not a fence refusal)", False, 1),
                ("", "Staging ownership takeover timed out after 390 seconds", False, 124),
            )
            for output, expected, is_fenced, exit_code in cases:
                with self.subTest(output=output, exit_code=exit_code):
                    env = dict(base_env, MOCK_CONTROL_OUTPUT=output, MOCK_CONTROL_EXIT=str(exit_code))
                    proc = subprocess.run(
                        ["bash", "-c", shell], cwd=ROOT / "wrangler", env=env,
                        capture_output=True, text=True, timeout=10,
                    )
                    output_text = proc.stdout + proc.stderr
                    self.assertEqual(proc.returncode, 1, output_text)
                    self.assertIn(expected, output_text)
                    self.assertEqual("release_fence" in output_text, is_fenced)

    def test_staging_takeover_outer_timeout_exceeds_the_client_retry_window(self):
        # The workflow's `timeout` must never kill the control client inside
        # its own retry window: a final attempt may start at the window edge
        # and still spend one GET plus one POST, each bounded by the client's
        # AbortSignal. Killing it there could terminate it after the POST
        # committed an epoch and roll back a healthy deploy. Pin both sides:
        # above window + one in-flight attempt, yet close enough that a true
        # hang still fails fast instead of fencing staging.
        steps = self.workflows["deploy-staging.yml"]["jobs"]["deploy"]["steps"]
        run = next(step for step in steps if step.get("id") == "takeover")["run"]
        outer = re.search(r"timeout --signal=TERM --kill-after=\d+s (\d+)s", run)
        self.assertIsNotNone(outer, run)
        client = (ROOT / "wrangler/scripts/ownership-control.mjs").read_text(encoding="utf-8")
        window = re.search(r"takeoverWindowMs = (\d+)", client)
        abort = re.search(r"AbortSignal\.timeout\((\d+)\)", client)
        self.assertIsNotNone(window)
        self.assertIsNotNone(abort)
        outer_ms = int(outer.group(1)) * 1000
        minimum_ms = int(window.group(1)) + 2 * int(abort.group(1))
        self.assertGreater(outer_ms, minimum_ms)
        self.assertLess(outer_ms, minimum_ms + 120_000)
        self.assertIn(f"timed out after {outer.group(1)} seconds", run)

    def test_staging_deploy_has_no_job_condition(self):
        staging = self.workflows["deploy-staging.yml"]
        self.assertEqual(staging_dispatch_errors(staging), [])
        self.assertEqual(staging_active_errors(staging), [])
        self.assertEqual(schema_gate_errors(staging), [])
        self.assertEqual(workflow_policy_errors(self.workflows), [])
        self.assertEqual(staging["jobs"]["deploy"]["environment"], "staging")
        self.assertNotIn("if", staging["jobs"]["deploy"])

    def test_any_job_condition_on_staging_deploy_fails(self):
        # The live deploy job carries no `if` at all: a job-level condition
        # would silently skip deploys on some SHAs (including the old
        # `if: ${{ false }}` suspension), leaving the production guard
        # refusing those SHAs with no deploy ever running.
        for guard in ("${{ false }}", "true", "${{ true }}", "${{ vars.ENABLE_STAGING }}",
                      "${{ github.ref == 'refs/heads/main' }}", "${{ inputs.deploy }}",
                      "${{ always() }}"):
            with self.subTest(guard=guard):
                workflows = deepcopy(self.workflows)
                workflows["deploy-staging.yml"]["jobs"]["deploy"]["if"] = guard
                self.assertTrue(workflow_policy_errors(workflows))
                self.assertTrue(staging_active_errors(workflows["deploy-staging.yml"]))

    def test_dispatch_inputs_cannot_arm_the_release_fence(self):
        # The workflow_dispatch inputs block must not gain an arming switch:
        # an attacker-readable input the steps could consult would be an
        # unreviewed deploy route outside the pinned dispatch shape. Each
        # mutation below must trip staging_dispatch_errors (surfaced through
        # workflow_policy_errors on the real inventory).
        for dispatch in ({"inputs": {"deploy": {"description": "deploy now", "type": "boolean", "default": False}}},
                         {"inputs": {"release_fence": {"description": "x", "type": "boolean", "default": True}}},
                         {"inputs": {"enable": {"description": "x", "type": "boolean", "default": False}}},
                         {"inputs": {}},
                         "just-a-string"):
            with self.subTest(dispatch=dispatch):
                workflows = deepcopy(self.workflows)
                workflows["deploy-staging.yml"]["on"]["workflow_dispatch"] = dispatch
                self.assertTrue(workflow_policy_errors(workflows))

    def test_gateway_failure_injection_is_dispatch_only_and_never_forwarded(self):
        workflows = self.workflows
        self.assertEqual(staging_gateway_injection_errors(workflows), [])
        self.assertEqual(staging_dispatch_errors(workflows["deploy-staging.yml"]), [])
        steps = workflows["deploy-staging.yml"]["jobs"]["deploy"]["steps"]
        armed = [s for s in steps if "INJECT_GATEWAY_FAILURE" in str(s)]
        self.assertEqual(len(armed), 1)
        index = steps.index(armed[0])
        mutations = {
            # Keep the explicit event guard and the opt-in default.
            "expression without dispatch guard": lambda w: w["jobs"]["deploy"]["steps"][index]["env"]
                .__setitem__("INJECT_GATEWAY_FAILURE", "${{ inputs.inject_gateway_failure }}"),
            "expression constant true": lambda w: w["jobs"]["deploy"]["steps"][index]["env"]
                .__setitem__("INJECT_GATEWAY_FAILURE", "true"),
            "prepare flag unconditional": lambda w: w["jobs"]["deploy"]["steps"][index]
                .__setitem__("run", "python3 ../scripts/staging_rollout.py prepare --inject-gateway-failure"),
            "input defaults true": lambda w: w["on"]["workflow_dispatch"]["inputs"]["inject_gateway_failure"]
                .__setitem__("default", True),
            "input removed": lambda w: w["on"]["workflow_dispatch"]["inputs"].pop("inject_gateway_failure"),
            "second reader step": lambda w: w["jobs"]["deploy"]["steps"][0]
                .setdefault("env", {}).__setitem__("INJECT_GATEWAY_FAILURE", "true"),
        }
        for label, mutate in mutations.items():
            with self.subTest(label):
                changed = deepcopy(workflows)
                mutate(changed["deploy-staging.yml"])
                self.assertTrue(
                    staging_gateway_injection_errors(changed)
                    or staging_dispatch_errors(changed["deploy-staging.yml"]),
                    label,
                )
                self.assertTrue(workflow_policy_errors(changed), label)
        # Production (or any other workflow) mentioning the switch at all
        # is a forwarding route, whatever the surrounding shape.
        for name in ("deploy-production.yml", "check.yml"):
            with self.subTest(forwarded=name):
                changed = deepcopy(workflows)
                job = next(iter(changed[name]["jobs"].values()))
                job.setdefault("env", {})["FORWARD"] = "${{ inputs.inject_gateway_failure }}"
                self.assertTrue(staging_gateway_injection_errors(changed))
                self.assertTrue(workflow_policy_errors(changed))

    def test_error_rate_gate_is_dispatch_gated_and_never_forwarded(self):
        workflows = self.workflows
        self.assertEqual(staging_error_rate_gate_errors(workflows), [])
        self.assertEqual(staging_dispatch_errors(workflows["deploy-staging.yml"]), [])
        steps = workflows["deploy-staging.yml"]["jobs"]["deploy"]["steps"]
        armed = [s for s in steps if "INJECT_ERROR_RATE_SPIKE" in str(s)]
        self.assertEqual(len(armed), 1)
        self.assertEqual(armed[0].get("id"), "error_rate_gate")
        index = steps.index(armed[0])
        mutations = {
            # Keep the explicit event guard and the opt-in default.
            "expression without dispatch guard": lambda w: w["jobs"]["deploy"]["steps"][index]["env"]
                .__setitem__("INJECT_ERROR_RATE_SPIKE", "${{ inputs.inject_error_rate_spike }}"),
            "expression constant true": lambda w: w["jobs"]["deploy"]["steps"][index]["env"]
                .__setitem__("INJECT_ERROR_RATE_SPIKE", "true"),
            "rehearsal flag unconditional": lambda w: w["jobs"]["deploy"]["steps"][index]
                .__setitem__("run", "node scripts/promotion-error-gate.mjs --rehearsal-firing '[\"rest_5xx_rate\"]'"),
            "input defaults true": lambda w: w["on"]["workflow_dispatch"]["inputs"]["inject_error_rate_spike"]
                .__setitem__("default", True),
            "input removed": lambda w: w["on"]["workflow_dispatch"]["inputs"].pop("inject_error_rate_spike"),
            "second reader step": lambda w: w["jobs"]["deploy"]["steps"][0]
                .setdefault("env", {}).__setitem__("INJECT_ERROR_RATE_SPIKE", "true"),
            "switch off the gate step": lambda w: w["jobs"]["deploy"]["steps"][index]
                .__setitem__("id", "unrelated"),
        }
        for label, mutate in mutations.items():
            with self.subTest(label):
                changed = deepcopy(workflows)
                mutate(changed["deploy-staging.yml"])
                self.assertTrue(
                    staging_error_rate_gate_errors(changed)
                    or staging_dispatch_errors(changed["deploy-staging.yml"]),
                    label,
                )
                self.assertTrue(workflow_policy_errors(changed), label)
        # Production has no fault input at all. Reintroducing even an unarmed
        # input, forwarding a switch or weakening automatic recovery fails.
        self.assertEqual(production_error_rate_gate_errors(workflows["deploy-production.yml"]), [])
        prod_steps = workflows["deploy-production.yml"]["jobs"]["production"]["steps"]
        self.assertEqual([s for s in prod_steps if "INJECT_ERROR_RATE_SPIKE" in str(s)], [])
        gate = [s for s in prod_steps if s.get("id") == "error_rate_gate"]
        self.assertEqual(len(gate), 1)
        prod_index = prod_steps.index(gate[0])
        prod_mutations = {
            "drill switch re-armed on the gate": lambda w: w["jobs"]["production"]["steps"][prod_index]["env"]
                .__setitem__("INJECT_ERROR_RATE_SPIKE", ERROR_RATE_EXPRESSION),
            "drill switch constant true": lambda w: w["jobs"]["production"]["steps"][prod_index]["env"]
                .__setitem__("INJECT_ERROR_RATE_SPIKE", "true"),
            "rehearsal flag on the gate": lambda w: w["jobs"]["production"]["steps"][prod_index]
                .__setitem__("run", str(w["jobs"]["production"]["steps"][prod_index]["run"])
                             + " --rehearsal-firing '[\"rest_5xx_rate\"]'"),
            "retired input returns": lambda w: w["on"]["workflow_dispatch"]["inputs"].update(
                {"inject_error_rate_spike": {"type": "boolean", "default": False}}),
            "renamed fault input": lambda w: w["on"]["workflow_dispatch"]["inputs"].update(
                {"drill": {"type": "boolean", "default": False}}),
            "another production step reads it": lambda w: w["jobs"]["production"]["steps"][0]
                .setdefault("env", {}).__setitem__("SPIKE", "${{ inputs.inject_error_rate_spike }}"),
            "gate step removed": lambda w: w["jobs"]["production"]["steps"][prod_index]
                .__setitem__("id", "unrelated"),
            "gate without the deploy-mode condition": lambda w: w["jobs"]["production"]["steps"][prod_index]
                .pop("if"),
            "staging scrape token": lambda w: w["jobs"]["production"]["steps"][prod_index]["env"]
                .__setitem__("METRICS_SCRAPE_TOKEN", "${{ secrets.STAGING_METRICS_SCRAPE_TOKEN }}"),
            "tooling from the guarded SHA": lambda w: w["jobs"]["production"]["steps"][prod_index]
                .__setitem__("run", str(w["jobs"]["production"]["steps"][prod_index]["run"])
                             .replace("../tooling/wrangler/scripts/promotion-error-gate.mjs",
                                      "wrangler/scripts/promotion-error-gate.mjs")),
        }
        for label, mutate in prod_mutations.items():
            with self.subTest(label):
                changed = deepcopy(workflows)
                mutate(changed["deploy-production.yml"])
                self.assertTrue(
                    production_error_rate_gate_errors(changed["deploy-production.yml"]),
                    label,
                )
                self.assertTrue(workflow_policy_errors(changed), label)
        # Rehearsal inputs must never be forwarded to other workflows.
        for name in ("check.yml",):
            with self.subTest(forwarded=name):
                changed = deepcopy(workflows)
                job = next(iter(changed[name]["jobs"].values()))
                job.setdefault("env", {})["FORWARD"] = "${{ inputs.inject_error_rate_spike }}"
                self.assertTrue(staging_error_rate_gate_errors(changed))
                self.assertTrue(workflow_policy_errors(changed))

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

    def test_remediation_fault_injection_is_dispatch_only_and_never_forwarded(self):
        workflows = self.workflows
        self.assertEqual(staging_fault_injection_errors(workflows), [])
        self.assertEqual(staging_dispatch_errors(workflows["deploy-staging.yml"]), [])
        steps = workflows["deploy-staging.yml"]["jobs"]["deploy"]["steps"]
        armed = [s for s in steps if "INJECT_VOICE_STALL" in str(s)]
        self.assertEqual(len(armed), 1)
        index = steps.index(armed[0])
        mutations = {
            # Keep the explicit event guard and the opt-in default.
            "expression without dispatch guard": lambda w: w["jobs"]["deploy"]["steps"][index]["env"]
                .__setitem__("INJECT_VOICE_STALL", "${{ inputs.inject_voice_stall }}"),
            "expression constant true": lambda w: w["jobs"]["deploy"]["steps"][index]["env"]
                .__setitem__("INJECT_UNPAIRED_DISCONNECT", "true"),
            "prepare flag unconditional": lambda w: w["jobs"]["deploy"]["steps"][index]
                .__setitem__("run", "python3 ../scripts/staging_rollout.py prepare --inject-voice-stall"),
            "input defaults true": lambda w: w["on"]["workflow_dispatch"]["inputs"]["inject_voice_stall"]
                .__setitem__("default", True),
            "input removed": lambda w: w["on"]["workflow_dispatch"]["inputs"].pop("inject_unpaired_disconnect"),
            "second reader step": lambda w: w["jobs"]["deploy"]["steps"][0]
                .setdefault("env", {}).__setitem__("INJECT_VOICE_STALL", "true"),
        }
        for label, mutate in mutations.items():
            with self.subTest(label):
                changed = deepcopy(workflows)
                mutate(changed["deploy-staging.yml"])
                self.assertTrue(
                    staging_fault_injection_errors(changed)
                    or staging_dispatch_errors(changed["deploy-staging.yml"]),
                    label,
                )
                self.assertTrue(workflow_policy_errors(changed), label)
        # Production (or any other workflow) mentioning any fault marker at
        # all is a forwarding route, whatever the surrounding shape.
        for name in ("deploy-production.yml", "check.yml"):
            with self.subTest(forwarded=name):
                changed = deepcopy(workflows)
                job = next(iter(changed[name]["jobs"].values()))
                job.setdefault("env", {})["FORWARD"] = "${{ inputs.inject_voice_stall }}"
                self.assertTrue(staging_fault_injection_errors(changed))
                self.assertTrue(workflow_policy_errors(changed))

    def test_cloudflare_secrets_stay_environment_scoped(self):
        workflows = self.workflows
        self.assertEqual(cloudflare_environment_errors(workflows), [])
        self.assertEqual(secret_expression_names("${{ '" + "''" * 99 + " secrets.x"), (set(), False))  # no backtracking
        def staging_env(value):
            return lambda w: w["deploy-staging.yml"]["jobs"]["deploy"].setdefault("env", {}).__setitem__("T", value)

        mutations = {
            "staging deploy loses its environment": lambda w:
                w["deploy-staging.yml"]["jobs"]["deploy"].pop("environment"),
            "production loses its environment": lambda w:
                w["deploy-production.yml"]["jobs"]["production"].pop("environment"),
            "a non-environment job reads the pair": lambda w:
                next(iter(w["ci.yml"]["jobs"].values()))
                .setdefault("env", {}).__setitem__(
                    "T", "${{ secrets.CLOUDFLARE_API_TOKEN }}"),
            # #3051: staging uses a token scoped to the staging Workers.
            "staging reads the account-wide deploy token": lambda w:
                w["deploy-staging.yml"]["jobs"]["deploy"].setdefault("env", {}).__setitem__(
                    "T", "${{ secrets.CLOUDFLARE_API_TOKEN }}"),
            "staging reads the deploy token by a lowercase name": lambda w:
                w["deploy-staging.yml"]["jobs"]["deploy"].setdefault("env", {}).__setitem__(
                    "T", "${{ secrets.cloudflare_api_token }}"),
            "staging reads the deploy token by index": lambda w:
                w["deploy-staging.yml"]["jobs"]["deploy"].setdefault("env", {}).__setitem__(
                    "T", "${{ secrets['CLOUDFLARE_API_TOKEN'] }}"),
            "staging dumps every secret": lambda w:
                w["deploy-staging.yml"]["jobs"]["deploy"].setdefault("env", {}).__setitem__(
                    "T", "${{ toJSON(secrets) }}"),
            "staging reads the deploy token from the workflow env": lambda w:
                w["deploy-staging.yml"].__setitem__("env", {"T": "${{ secrets.CLOUDFLARE_API_TOKEN }}"}),
            "staging reads the deploy token through padded brackets": lambda w:
                w["deploy-staging.yml"]["jobs"]["deploy"].setdefault("env", {}).__setitem__(
                    "T", "${{ secrets ['CLOUDFLARE_API_TOKEN'] }}"),
            "staging dumps every secret through padded toJSON": lambda w:
                w["deploy-staging.yml"]["jobs"]["deploy"].setdefault("env", {}).__setitem__(
                    "T", "${{ toJson (secrets) }}"),
            "staging reads the deploy token through a spaced dot": lambda w:
                w["deploy-staging.yml"]["jobs"]["deploy"].setdefault("env", {}).__setitem__(
                    "T", "${{ secrets . CLOUDFLARE_API_TOKEN }}"),
            "production reads the staging-scoped token": lambda w:
                w["deploy-production.yml"]["jobs"]["production"].setdefault("env", {}).__setitem__(
                    "T", "${{ secrets.STAGING_CLOUDFLARE_API_TOKEN }}"),
            "a non-staging job reads the production probe token": lambda w:
                next(iter(w["ci.yml"]["jobs"].values())).setdefault("env", {}).__setitem__(
                    "T", "${{ secrets.PRODUCTION_PROBE_CLOUDFLARE_API_TOKEN }}"),
        }
        deploy, dynamic = "staging jobs must use", "dynamic secret access"
        expected_rule = {}
        for label, rule, value in (
            ("staging reads the deploy token through tab padding", deploy, "${{\tsecrets\t.\tCLOUDFLARE_API_TOKEN }}"),
            ("staging dumps every secret through doubled parentheses", dynamic, "${{ toJSON((secrets)) }}"),
            ("staging reads every secret through a wildcard", dynamic, "${{ secrets.* }}"),
            ("staging hides the deploy token behind a quoted closing brace", deploy, "${{ ('}}' && secrets.CLOUDFLARE_API_TOKEN) }}"),
            ("staging hides a secret dump behind a quoted closing brace", dynamic, "${{ format('{0}}}', secrets) }}"),
        ):
            expected_rule[label] = rule
            mutations[label] = lambda w, value=value: w["deploy-staging.yml"]["jobs"]["deploy"].setdefault(
                "env", {}).__setitem__("T", value)
        for label, mutate in mutations.items():
            with self.subTest(label):
                changed = deepcopy(workflows)
                mutate(changed)
                errors = "; ".join(cloudflare_environment_errors(changed))
                self.assertTrue(errors, label)
                self.assertIn(expected_rule.get(label, ""), errors, label)
                self.assertTrue(workflow_policy_errors(changed), label)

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

    def test_pinned_sha_is_dispatch_only_and_ancestor_checked(self):
        workflows = self.workflows
        staging = workflows["deploy-staging.yml"]
        self.assertEqual(staging_pinned_sha_errors(workflows), [])
        self.assertEqual(staging_dispatch_errors(staging), [])
        for job_id in ("schema-gate", "roles-gate", "deploy"):
            job = staging["jobs"][job_id]
            checkout = next(step for step in job["steps"]
                            if str(step.get("uses", "")).startswith("actions/checkout@"))
            self.assertEqual(checkout["with"]["ref"], DEPLOY_SHA_EXPRESSION)
            self.assertEqual(checkout["with"]["fetch-depth"], "0")
            sha_step = next(step for step in job["steps"]
                            if step.get("name") == "Deploy SHA must be exact and reachable from main")
            self.assertEqual(sha_step["env"]["SOURCE_SHA"], DEPLOY_SHA_EXPRESSION)
        gate_run = next(step for step in staging["jobs"]["schema-gate"]["steps"]
                        if "staging_schema_gate.py" in str(step.get("run", "")))
        self.assertEqual(gate_run["env"]["SOURCE_SHA"], DEPLOY_SHA_EXPRESSION)

        # Deploy step indices: the workflow-head tooling checkout sits at [1],
        # so the SHA step is [2] there (schema-gate and roles-gate are
        # unchanged at [1]).
        def swap_shape_after_equality(workflow):
            run = workflow["jobs"]["deploy"]["steps"][2]["run"]
            lines = run.splitlines()
            case_i = next(i for i, line in enumerate(lines) if line.strip().startswith("case "))
            test_i = next(i for i, line in enumerate(lines) if "git rev-parse HEAD" in line)
            lines[case_i], lines[test_i] = lines[test_i], lines[case_i]
            workflow["jobs"]["deploy"]["steps"][2]["run"] = "\n".join(lines)

        mutations = {
            # An empty dispatch must deploy the workflow head, never a constant.
            "checkout ref constant": lambda w: w["jobs"]["deploy"]["steps"][0]["with"]
                .__setitem__("ref", "main"),
            "checkout ref without dispatch guard": lambda w: w["jobs"]["deploy"]["steps"][0]["with"]
                .__setitem__("ref", "${{ inputs.sha }}"),
            "checkout ref removed": lambda w: w["jobs"]["deploy"]["steps"][0]["with"].pop("ref"),
            "deploy checkout shallow": lambda w: w["jobs"]["deploy"]["steps"][0]["with"]
                .__setitem__("fetch-depth", "1"),
            "SHA env constant": lambda w: w["jobs"]["deploy"]["steps"][2]["env"]
                .__setitem__("SOURCE_SHA", "abc"),
            "workflow ref env constant": lambda w: w["jobs"]["deploy"]["steps"][2]["env"]
                .__setitem__("WORKFLOW_REF", "refs/heads/main"),
            "workflow ref check dropped": lambda w: w["jobs"]["deploy"]["steps"][2]
                .__setitem__("run", "\n".join(line for line in
                                             w["jobs"]["deploy"]["steps"][2]["run"].splitlines()
                                             if "WORKFLOW_REF" not in line)),
            "ancestry check dropped": lambda w: w["jobs"]["deploy"]["steps"][2]
                .__setitem__("run", "\n".join(line for line in
                                             w["jobs"]["deploy"]["steps"][2]["run"].splitlines()
                                             if "merge-base" not in line)),
            "ancestry rejection goes green": lambda w: w["jobs"]["deploy"]["steps"][2]
                .__setitem__("run", w["jobs"]["deploy"]["steps"][2]["run"]
                             .replace("exit 1", "exit 0")),
            "ancestry-only rejection goes green": lambda w: [
                job["steps"][2 if job is w["jobs"]["deploy"] else 1].__setitem__(
                    "run", job["steps"][2 if job is w["jobs"]["deploy"] else 1]["run"].replace(
                        'git merge-base --is-ancestor "$SOURCE_SHA" origin/main || '
                        '{ echo "::error::$SOURCE_SHA is not an ancestor of origin/main" >&2; exit 1; }',
                        'git merge-base --is-ancestor "$SOURCE_SHA" origin/main || '
                        '{ echo "::error::$SOURCE_SHA is not an ancestor of origin/main" >&2; exit 0; }'))
                for job in (w["jobs"]["schema-gate"], w["jobs"]["roles-gate"], w["jobs"]["deploy"])],
            "hex enforcement dropped": lambda w: w["jobs"]["deploy"]["steps"][2]
                .__setitem__("run", "\n".join(line for line in
                                             w["jobs"]["deploy"]["steps"][2]["run"].splitlines()
                                             if "${#SOURCE_SHA}" not in line)),
            "shape check after equality": swap_shape_after_equality,
            "second sha reader": lambda w: w["jobs"]["deploy"]["steps"][3]
                .setdefault("env", {}).__setitem__("EXTRA_SHA", DEPLOY_SHA_EXPRESSION),
            "sha input removed": lambda w: w["on"]["workflow_dispatch"]["inputs"].pop("sha"),
            "sha input boolean": lambda w: w["on"]["workflow_dispatch"]["inputs"]["sha"]
                .__setitem__("type", "boolean"),
            "sha default armed": lambda w: w["on"]["workflow_dispatch"]["inputs"]["sha"]
                .__setitem__("default", "abc"),
        }
        for label, mutate in mutations.items():
            with self.subTest(label):
                changed = deepcopy(workflows)
                mutate(changed["deploy-staging.yml"])
                self.assertTrue(
                    staging_pinned_sha_errors(changed)
                    or staging_dispatch_errors(changed["deploy-staging.yml"]),
                    label,
                )
                self.assertTrue(workflow_policy_errors(changed), label)
        # Any other workflow mentioning the switch is a forwarding route,
        # except deploy-production and release, which carry their own
        # reviewed sha inputs.
        for name in ("check.yml", "staging-migrate.yml"):
            with self.subTest(forwarded=name):
                changed = deepcopy(workflows)
                job = next(iter(changed[name]["jobs"].values()))
                job.setdefault("env", {})["FORWARD"] = "${{ inputs.sha }}"
                self.assertTrue(staging_pinned_sha_errors(changed))
                self.assertTrue(workflow_policy_errors(changed))

    def test_soak_hold_defers_rehearsals_and_never_skips_silently(self):
        staging = self.workflows["deploy-staging.yml"]
        self.assertEqual(soak_hold_errors(staging), [])
        self.assertEqual(schema_gate_errors(staging), [])
        self.assertEqual(roles_gate_errors(staging), [])
        self.assertEqual(staging["jobs"]["schema-gate"].get("needs"), "soak-hold")
        self.assertEqual(staging["jobs"]["roles-gate"].get("needs"), "soak-hold")
        # A hold never becomes a quiet green: the gates and the deploy carry
        # no `if`, so a failed hold skips them and fails the run red, which
        # the production guard refuses as staging history.
        for job_id in ("soak-hold", "schema-gate", "roles-gate", "deploy"):
            self.assertNotIn("if", staging["jobs"][job_id])
        mutations = {
            "hold job removed": lambda w: w["jobs"].pop("soak-hold"),
            "hold gains a condition": lambda w: w["jobs"]["soak-hold"].__setitem__("if", "true"),
            "hold waits on a gate": lambda w: w["jobs"]["soak-hold"].__setitem__("needs", "deploy"),
            "hold reads a secret": lambda w: w["jobs"]["soak-hold"]["steps"][0]["env"]
                .__setitem__("TOKEN", "${{ secrets.X }}"),
            "hold reads an input": lambda w: w["jobs"]["soak-hold"]["steps"][0]["env"]
                .__setitem__("FLAG", "${{ inputs.sha }}"),
            "deadline var renamed": lambda w: w["jobs"]["soak-hold"]["steps"][0]["env"]
                .__setitem__("HOLD_UNTIL", "${{ vars.OTHER }}"),
            "max window widened": lambda w: w["jobs"]["soak-hold"]["steps"][0]
                .__setitem__("run", w["jobs"]["soak-hold"]["steps"][0]["run"].replace("14400", "99999")),
            "summary dropped": lambda w: w["jobs"]["soak-hold"]["steps"][0]
                .__setitem__("run", "\n".join(line for line in
                                             w["jobs"]["soak-hold"]["steps"][0]["run"].splitlines()
                                             if "GITHUB_STEP_SUMMARY" not in line)),
            "deferral goes green": lambda w: w["jobs"]["soak-hold"]["steps"][0]
                .__setitem__("run", w["jobs"]["soak-hold"]["steps"][0]["run"].replace("exit 1", "exit 0")),
            "gate stops waiting": lambda w: w["jobs"]["schema-gate"].pop("needs"),
            "gate waits on deploy": lambda w: w["jobs"]["schema-gate"].__setitem__("needs", "deploy"),
        }
        for label, mutate in mutations.items():
            with self.subTest(label):
                changed = deepcopy(self.workflows)
                mutate(changed["deploy-staging.yml"])
                self.assertTrue(
                    soak_hold_errors(changed["deploy-staging.yml"])
                    or schema_gate_errors(changed["deploy-staging.yml"])
                    or roles_gate_errors(changed["deploy-staging.yml"]),
                    label,
                )
                self.assertTrue(workflow_policy_errors(changed), label)

    def test_user_flow_synthetic_gates_certification_on_the_exact_sha(self):
        staging = self.workflows["deploy-staging.yml"]
        self.assertEqual(user_flow_synthetic_errors(staging), [])
        probe = lambda w: next(step for step in w["jobs"]["user-flow-synthetic"]["steps"]
                               if "staging_health_contract_probe.py" in str(step.get("run", "")))
        mutations = {
            "renamed": lambda w: w["jobs"]["user-flow-synthetic"].__setitem__("name", "synthetic"),
            "conditional": lambda w: w["jobs"]["user-flow-synthetic"].__setitem__("if", "false"),
            "tolerated": lambda w: probe(w).__setitem__("continue-on-error", "true"),
            "head sha only": lambda w: probe(w)["env"].__setitem__("EXPECTED_SHA", "${{ github.sha }}"),
            "probe job changes working directory": lambda w: w["jobs"]["user-flow-synthetic"].update(
                {"defaults": {"run": {"working-directory": "wrangler"}}}),
            "probe inherits a different working directory": lambda w: w.update(
                {"defaults": {"run": {"working-directory": "wrangler"}}}),
            "probe inherits workflow environment": lambda w: w.update({"env": {"FIXTURE_FLAG": "1"}}),
            "probe adds an action before readiness": lambda w: w["jobs"]["user-flow-synthetic"]["steps"].insert(
                2, {"uses": "fixture/extra-action@" + "a" * 40}),
            "no sha pin": lambda w: probe(w).__setitem__(
                "run", probe(w)["run"].replace('--expected-sha "$EXPECTED_SHA" ', "")),
            "empty origin passes": lambda w: probe(w).__setitem__(
                "run", probe(w)["run"].replace("exit 1", "exit 0")),
            "secret read": lambda w: probe(w)["env"].__setitem__("TOKEN", "${{ secrets.X }}"),
            "secret interpolation": lambda w: probe(w).__setitem__("run", probe(w)["run"] + "\necho ${{ secrets.X }}"),
            "unset preview": lambda w: probe(w).__setitem__("run", "unset STAGING_PREVIEW_AUTHORIZATION\n" + probe(w)["run"]),
            "write grant": lambda w: w["jobs"]["user-flow-synthetic"].__setitem__(
                "permissions", {"contents": "write"}),
            "preview token unconditional": lambda w: probe(w)["env"].update({
                "STAGING_PREVIEW_AUTHORIZATION": STAGING_CONTROL_ENV["OWNERSHIP_CONTROL_TOKEN"]}),
            "append voice lane to the receipt step": lambda w: probe(w).update({
                "run": probe(w)["run"] + "\npython3 scripts/staging_voice_synthetic.py"}),
            "append lease acquisition to the receipt step": lambda w: probe(w).update({
                "run": probe(w)["run"] + '\nnode wrangler/scripts/staging-use-"pipeline.mjs" begin'}),
            "certify ignores it": lambda w: w["jobs"]["certify-promotion"].__setitem__(
                "needs", ["deploy", "voice-synthetic", "pinned-history-guard"]),
        }
        for label, mutate in mutations.items():
            with self.subTest(label):
                changed = deepcopy(self.workflows)
                mutate(changed["deploy-staging.yml"])
                self.assertTrue(user_flow_synthetic_errors(changed["deploy-staging.yml"]), label)
                self.assertTrue(workflow_policy_errors(changed), label)

    def test_user_flow_synthetic_pins_checkout_scope_and_provenance(self):
        staging = self.workflows["deploy-staging.yml"]
        self.assertEqual(user_flow_synthetic_errors(staging), [])
        checkout = staging["jobs"]["user-flow-synthetic"]["steps"][0]["with"]
        scope = checkout["sparse-checkout"].splitlines(keepends=True)
        overrides = {
            "extra path": {"sparse-checkout": checkout["sparse-checkout"] + "/scripts/\n"},
            "cone mode": {"sparse-checkout-cone-mode": "true"},
            "deployed SHA": {"ref": DEPLOY_SHA_EXPRESSION},
            "other repository": {"repository": "fixture/other"},
            "other directory": {"path": "other-checkout"},
            "different filter": {"filter": "tree:0"},
            "persisted credentials": {"persist-credentials": "true"},
            "full history": {"fetch-depth": "0"},
        }
        for missing in scope:
            overrides[f"missing {missing.strip()}"] = {
                "sparse-checkout": "".join(path for path in scope if path != missing)}
        variants = {label: {**checkout, **override} for label, override in overrides.items()}
        variants["full checkout"] = STAGING_TOOLING_STEPS[0]["with"]
        for label, options in variants.items():
            with self.subTest(label=label):
                changed = deepcopy(staging)
                changed["jobs"]["user-flow-synthetic"]["steps"][0]["with"] = options
                self.assertTrue(user_flow_synthetic_errors(changed))

    def test_user_flow_synthetic_loads_both_probes_from_scoped_checkout(self):
        staging = self.workflows["deploy-staging.yml"]
        self.assertEqual(user_flow_synthetic_errors(staging), [])
        checkout, _, ready, _, probe, _ = staging["jobs"]["user-flow-synthetic"]["steps"]
        with tempfile.TemporaryDirectory() as directory:
            runner_temp = Path(directory)
            worktree = runner_temp / "checkout"
            for pattern in checkout["with"]["sparse-checkout"].splitlines():
                path = pattern.removeprefix("/")
                target = worktree / path
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes((ROOT / path).read_bytes())
            receipt = runner_temp / "staging-use-user-flow.jsonl"
            env = {
                "PATH": os.environ.get("PATH", os.defpath),
                # An unparseable origin reaches both commands and cannot make an HTTP request.
                "STAGING_WORKER_URL": "https://[",
                "STAGING_USE_RECEIPT": str(receipt),
                "RUNNER_TEMP": str(runner_temp),
                "EXPECTED_SHA": "a" * 40,
            }
            node = subprocess.run(shlex.split(ready["run"]), cwd=worktree, env=env,
                                  capture_output=True, text=True, timeout=5, check=False)
            self.assertEqual((node.returncode, node.stderr), (1, "staging_origin_invalid\n"), node.stderr)
            self.assertEqual(node.stdout, receipt.read_text())
            self.assertEqual([json.loads(line)["action"] for line in node.stdout.splitlines()], ["attempt", "failed"])
            python = subprocess.run(["bash", "-eo", "pipefail", "-c", probe["run"]], cwd=worktree, env=env,
                                    capture_output=True, text=True, timeout=5, check=False)
            self.assertEqual((python.returncode, python.stderr), (2, ""), python.stderr)
            self.assertIn("FAIL origin: refusing: not the two-bot-next-staging workers.dev origin", python.stdout)
            self.assertFalse((runner_temp / "staging-user-flow-synthetic.json").exists())

    def test_qualification_assertions_are_exact_and_keep_secrets_out_of_consumers(self):
        for job_id, entry, receipt, artifact in (
                ("user-flow-synthetic", "staging_health_contract_probe.py", "staging-use-user-flow.jsonl", "staging-use-user-flow"),
                ("certify-promotion", "scripts/bot_promotion.py certify", "staging-use-certify.jsonl", "staging-use-certify")):
            job = self.workflows["deploy-staging.yml"]["jobs"][job_id]
            check = lambda changed: staging_qualification_assert_errors(changed, job_id, entry, receipt, artifact)
            self.assertEqual(check(job), [])
            ready = lambda changed: next(step for step in changed["steps"]
                                         if step.get("run") == "node wrangler/scripts/staging-use.mjs ready")
            consume = lambda changed: next(step for step in changed["steps"] if entry in str(step.get("run", "")))
            mutations = {
                "wrong environment": lambda changed: changed.update({"environment": "production"}),
                "skipped assertion": lambda changed: ready(changed).update({"if": "false"}),
                "tolerated assertion": lambda changed: ready(changed).update({"continue-on-error": "true"}),
                "wrong attempt input": lambda changed: ready(changed)["env"].update({"STAGING_USE_EXPIRES_AT": "1"}),
                "wrong credential": lambda changed: ready(changed)["env"].update({"OWNERSHIP_CONTROL_TOKEN": "${{ secrets.OTHER }}"}),
                "consumer credential": lambda changed: consume(changed).setdefault("env", {}).update({"TOKEN": "${{ secrets.STAGING_OWNERSHIP_CONTROL_TOKEN }}"}),
                "consumer before assertion": lambda changed: changed["steps"].insert(0, changed["steps"].pop(changed["steps"].index(consume(changed)))),
                "no assertion": lambda changed: changed["steps"].remove(ready(changed)),
                "duplicate assertion": lambda changed: changed["steps"].append(deepcopy(ready(changed))),
                "extra mutation": lambda changed: changed["steps"].append({"run": "node wrangler/scripts/staging-use-pipeline.mjs begin"}),
            }
            for label, mutate in mutations.items():
                changed = deepcopy(job)
                mutate(changed)
                with self.subTest(job=job_id, mutation=label):
                    self.assertTrue(check(changed))

    def test_promotion_soak_keeps_cleanup_headroom_without_extending_authority(self):
        workflow = self.workflows["deploy-production.yml"]
        soak = soak_view(self.workflows)
        workflow = {**workflow, "jobs": {**workflow["jobs"], "soak": soak}}
        begin = next(step for step in soak["steps"] if step.get("id") == "staging-use-begin")
        self.assertEqual(begin["env"]["STAGING_USE_MINUTES"], "40")
        self.assertEqual(soak["timeout-minutes"], "50")
        self.assertEqual(production_errors(workflow), [])
        for timeout in ("40", "45", "51"):
            changed = deepcopy(workflow)
            changed["jobs"]["soak"]["timeout-minutes"] = timeout
            with self.subTest(timeout=timeout):
                self.assertTrue(production_errors(changed))
        changed = deepcopy(workflow)
        changed["jobs"]["soak"]["steps"][2]["env"]["STAGING_USE_MINUTES"] = "50"
        self.assertTrue(production_errors(changed), "job headroom must not become extra use authority")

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

    def test_soak_hold_shell_behaves(self):
        # Execute the actual hold-check shell: ordinary dispatch bypasses the
        # hold, and rehearsals check empty, expired, armed and invalid deadlines.
        # Deadlines sit minutes away from the real clock.
        import datetime
        import os
        import subprocess
        import tempfile
        step = self.workflows["deploy-staging.yml"]["jobs"]["soak-hold"]["steps"][0]
        shell = step["run"]
        now = datetime.datetime.now(datetime.timezone.utc).replace(microsecond=0)
        stamp = lambda moment: moment.strftime("%Y-%m-%dT%H:%M:%SZ")
        cases = (
            ("ordinary dispatch bypasses the hold", "false", stamp(now + datetime.timedelta(hours=1)), 0, ""),
            ("empty var means no hold", "true", "", 0, ""),
            ("expired hold fails open", "true", stamp(now - datetime.timedelta(minutes=1)), 0, "expired"),
            ("armed hold defers", "true", stamp(now + datetime.timedelta(hours=1)), 1,
             "dispatch a fresh authorized rehearsal with inject_error_rate_spike=true after expiry"),
            ("unparsable hold fails closed", "true", "not-a-timestamp", 1, ""),
            ("over-long hold fails closed", "true", stamp(now + datetime.timedelta(hours=5)), 1, ""),
        )
        for label, rehearsal, hold_until, expected_code, summary_needle in cases:
            with self.subTest(label):
                with tempfile.TemporaryDirectory() as temp_dir:
                    summary = Path(temp_dir) / "summary.md"
                    summary.write_text("", encoding="utf-8")
                    env = dict(os.environ, EVENT="workflow_dispatch", REHEARSAL=rehearsal,
                               HOLD_UNTIL=hold_until, GITHUB_STEP_SUMMARY=str(summary))
                    proc = subprocess.run(
                        ["bash", "-c", shell], cwd=str(ROOT), env=env,
                        capture_output=True, text=True, timeout=10,
                    )
                    output = proc.stdout + proc.stderr
                    self.assertEqual(proc.returncode, expected_code, output)
                    body = summary.read_text(encoding="utf-8")
                    if summary_needle:
                        self.assertIn(summary_needle, body)
                        self.assertIn(hold_until, body)
                    else:
                        self.assertEqual(body, "")
                    if expected_code == 1:
                        self.assertIn("::error::", output)

    def test_pinned_drill_deploy_stays_red(self):
        staging = self.workflows["deploy-staging.yml"]
        self.assertEqual(pinned_history_guard_errors(staging), [])
        self.assertEqual(staging["jobs"]["pinned-history-guard"].get("needs"), ["deploy", "voice-synthetic"])
        self.assertNotIn("if", staging["jobs"]["pinned-history-guard"])
        # The guard judges after the synthetic ran: a pinned drill still
        # deploys and still runs the synthetic; only the run verdict is red,
        # so the pin never reads as staging history for the workflow head.
        mutations = {
            "guard job removed": lambda w: w["jobs"].pop("pinned-history-guard"),
            "guard gains a condition": lambda w: w["jobs"]["pinned-history-guard"]
                .__setitem__("if", "true"),
            "guard stops waiting": lambda w: w["jobs"]["pinned-history-guard"].pop("needs"),
            "guard waits on deploy": lambda w: w["jobs"]["pinned-history-guard"]
                .__setitem__("needs", "deploy"),
            "guard reads a secret": lambda w: w["jobs"]["pinned-history-guard"]["steps"][0]["env"]
                .__setitem__("TOKEN", "${{ secrets.X }}"),
            "guard compares against a constant": lambda w: w["jobs"]["pinned-history-guard"]["steps"][0]["env"]
                .__setitem__("HEAD_SHA", "abc"),
            "head comparison dropped": lambda w: w["jobs"]["pinned-history-guard"]["steps"][0]
                .__setitem__("run", "\n".join(line for line in
                                             w["jobs"]["pinned-history-guard"]["steps"][0]["run"].splitlines()
                                             if '"$HEAD_SHA"' not in line)),
            "verdict goes green": lambda w: w["jobs"]["pinned-history-guard"]["steps"][0]
                .__setitem__("run", w["jobs"]["pinned-history-guard"]["steps"][0]["run"]
                             .replace("exit 1", "exit 0")),
            "raw second reader": lambda w: w["jobs"]["deploy"]["steps"][2]
                .setdefault("env", {}).__setitem__("EXTRA", "${{ inputs.sha }}"),
        }
        for label, mutate in mutations.items():
            with self.subTest(label):
                changed = deepcopy(self.workflows)
                mutate(changed["deploy-staging.yml"])
                self.assertTrue(
                    pinned_history_guard_errors(changed["deploy-staging.yml"])
                    or staging_pinned_sha_errors(changed),
                    label,
                )
                self.assertTrue(workflow_policy_errors(changed), label)

    def test_pinned_history_guard_shell_behaves(self):
        # Execute the actual guard shell: an empty pin and a pin equal to the
        # head pass (the deploy served the head), a pin below the head fails
        # with the reason naming both SHAs.
        import os
        import subprocess
        import tempfile
        step = self.workflows["deploy-staging.yml"]["jobs"]["pinned-history-guard"]["steps"][0]
        shell = step["run"]
        head, pin = "a" * 40, "b" * 40
        cases = (
            ("empty pin deploys the head", "", "", 0),
            ("pin equal to the head deploys the head", head, "", 0),
            ("pin below the head stays red", pin, "", 1),
            ("exact reviewed source qualifies", pin, pin, 0),
            ("wrong reviewed source stays red", pin, "c" * 40, 1),
        )
        for label, pinned, reviewed, expected_code in cases:
            with self.subTest(label):
                with tempfile.TemporaryDirectory() as temp_dir:
                    env = dict(os.environ, PINNED_SHA=pinned, HEAD_SHA=head, REVIEWED_SOURCE=reviewed)
                    proc = subprocess.run(
                        ["bash", "-c", shell], cwd=str(ROOT), env=env,
                        capture_output=True, text=True, timeout=10,
                    )
                    output = proc.stdout + proc.stderr
                    self.assertEqual(proc.returncode, expected_code, output)
                    if expected_code == 1:
                        self.assertIn("not staging history", output)
                        self.assertIn(pinned, output)
                        self.assertIn(head, output)

    def test_pinned_sha_shell_behaves(self):
        # Execute the actual SHA-check shells in a scratch git repo: a valid
        # ancestor passes and (in the deploy job) exports DEPLOY_SHA, while a
        # non-main or empty workflow ref, a short, uppercase, empty or branch
        # pin, a non-ancestor and a HEAD-mismatch all refuse with their reason. The temp remote's
        # origin/main is the ancestry root; each case checks out its commit
        # first, exactly as the workflow checkout lands on the pin before the
        # SHA step runs. The deploy shell runs from a subdirectory, mirroring
        # the deploy job's wrangler working directory.
        import os
        import subprocess
        import tempfile
        shells = {}
        for job_id in ("schema-gate", "roles-gate", "deploy"):
            job = self.workflows["deploy-staging.yml"]["jobs"][job_id]
            shells[job_id] = next(
                step for step in job["steps"]
                if step.get("name") == "Deploy SHA must be exact and reachable from main")["run"]
        with tempfile.TemporaryDirectory() as temp_dir:
            temp = Path(temp_dir)
            repo, origin = temp / "repo", temp / "origin.git"
            # Hermetic git: caller identity overrides (even empty ones),
            # ambient config paths and shell-startup injections (BASH_ENV,
            # ENV) must not leak into the scratch repo or redirect git.
            base_env = {key: value for key, value in os.environ.items()
                        if not (key.startswith("GIT_CONFIG_KEY_") or key.startswith("GIT_CONFIG_VALUE_"))}
            for key in ("GIT_AUTHOR_NAME", "GIT_AUTHOR_EMAIL",
                        "GIT_COMMITTER_NAME", "GIT_COMMITTER_EMAIL",
                        "GIT_CONFIG_COUNT", "BASH_ENV", "ENV"):
                base_env.pop(key, None)
            base_env.update(HOME=str(temp),
                            GIT_CONFIG_GLOBAL=str(temp / "gitconfig"),
                            GIT_CONFIG_SYSTEM=str(temp / "gitconfig-system"))
            # The SHA shells start with `git config --global`, which a
            # managed/shimmed git forbids; probe that capability and skip
            # there (the static needle, exit-count and mutation pins above
            # still run everywhere). Real runners execute the shells.
            probe = subprocess.run(
                ["git", "config", "--global", "--add", "paperclip.probe", "1"],
                cwd=str(temp), env=base_env,
                capture_output=True, text=True, timeout=30)
            if probe.returncode != 0:
                self.skipTest("git cannot write global config here; "
                              "SHA shells execute on real runners only")

            def git(*args, cwd):
                return subprocess.run(
                    ["git", "-c", "user.email=test@example.com", "-c", "user.name=test",
                     "-c", "init.defaultBranch=main", *args],
                    cwd=str(cwd), env=base_env,
                    capture_output=True, text=True, timeout=30, check=True)

            git("init", "--bare", origin.name, cwd=temp)
            git("init", repo.name, cwd=temp)
            (repo / "file.txt").write_text("ancestor\n", encoding="utf-8")
            git("add", "file.txt", cwd=repo)
            git("commit", "-m", "ancestor", cwd=repo)
            ancestor = git("rev-parse", "HEAD", cwd=repo).stdout.strip()
            (repo / "file.txt").write_text("head\n", encoding="utf-8")
            git("commit", "-am", "head", cwd=repo)
            head = git("rev-parse", "HEAD", cwd=repo).stdout.strip()
            git("remote", "add", "origin", str(origin), cwd=repo)
            git("push", "origin", "main", cwd=repo)
            git("checkout", "-b", "feature", ancestor, cwd=repo)
            (repo / "feature.txt").write_text("unmerged\n", encoding="utf-8")
            git("add", "feature.txt", cwd=repo)
            git("commit", "-m", "unmerged", cwd=repo)
            unmerged = git("rev-parse", "HEAD", cwd=repo).stdout.strip()
            (repo / "wrangler").mkdir()
            cases = (
                ("valid ancestor passes", head, head, "refs/heads/main", 0, ""),
                ("non-main workflow ref refuses", head, head, "refs/heads/feat/x", 1, "must run from main"),
                ("empty workflow ref refuses", head, head, "", 1, "must run from main"),
                ("short pin refuses", head, "abc123", "refs/heads/main", 1, "full 40-hex"),
                ("uppercase pin refuses", head, head.upper(), "refs/heads/main", 1, "full 40-hex"),
                ("empty pin refuses", head, "", "refs/heads/main", 1, "full 40-hex"),
                ("branch pin refuses", head, "main", "refs/heads/main", 1, "full 40-hex"),
                ("non-ancestor refuses", unmerged, unmerged, "refs/heads/main", 1, "not an ancestor"),
                ("head mismatch refuses", head, ancestor, "refs/heads/main", 1, "did not land"),
            )
            for label, checkout_ref, source_sha, workflow_ref, expected_code, needle in cases:
                with self.subTest(label):
                    git("checkout", checkout_ref, cwd=repo)
                    for job_id, shell in shells.items():
                        with self.subTest(job=job_id):
                            exported = temp / f"github-env-{job_id}"
                            exported.write_text("", encoding="utf-8")
                            env = dict(base_env, GITHUB_WORKSPACE=str(repo),
                                       SOURCE_SHA=source_sha, WORKFLOW_REF=workflow_ref,
                                       GITHUB_SHA=head, RECOVER_PRIOR_SHA="false", GITHUB_ENV=str(exported))
                            workdir = repo / "wrangler" if job_id == "deploy" else repo
                            proc = subprocess.run(
                                ["bash", "-e", "-c", "python3() { return 0; }\n" + shell], cwd=str(workdir), env=env,
                                capture_output=True, text=True, timeout=30,
                            )
                            output = proc.stdout + proc.stderr
                            self.assertEqual(proc.returncode, expected_code, output)
                            if expected_code == 1:
                                self.assertIn("::error::", output)
                                self.assertIn(needle, output)
                                self.assertEqual(exported.read_text(encoding="utf-8"), "")
                            elif job_id == "deploy":
                                self.assertEqual(exported.read_text(encoding="utf-8"),
                                                 f"DEPLOY_SHA={source_sha}\n")
                            else:
                                self.assertEqual(exported.read_text(encoding="utf-8"), "")

    def test_queued_staging_deploy_is_judged_against_its_pin_not_main_tip(self):
        import subprocess

        steps = self.workflows["deploy-staging.yml"]["jobs"]["deploy"]["steps"]
        sha_step = next(s for s in steps if s.get("name") == "Deploy SHA must be exact and reachable from main")
        # Main's moving tip is never read: a queued run keeps its workflow head and pin.
        self.assertNotIn("FETCH_HEAD", sha_step["run"])
        self.assertNotIn("superseded by main", sha_step["run"])
        git = '''python3() { return 0; }
        git() {
            case "$*" in
                'rev-parse HEAD') printf '%s\n' "$SOURCE_SHA" ;;
                'fetch origin main') return "$FETCH_STATUS" ;;
                "merge-base --is-ancestor $GITHUB_SHA origin/main") return "$HEAD_ANCESTOR_STATUS" ;;
                "diff --quiet $GITHUB_SHA origin/main -- :(top) :(top,exclude)crates :(top,exclude)docs") return "$DIFF_STATUS" ;;
                config*|'merge-base --is-ancestor '*) return 0 ;;
                *) return 2 ;;
            esac
        }\n'''
        tip, prior = "a" * 40, "b" * 40
        # (source, workflow head, recovery, reviewed plan, fetch, head ancestor, tooling diff, allowed, needle)
        for source, workflow, recovery, plan, fetch, ancestor, diff, allowed, needle in (
            (tip, tip, "false", "", "0", "0", "1", True, ""),              # current ordinary deploy
            (prior, prior, "false", "", "0", "0", "1", True, ""),          # main advanced in the queue: still its own pin
            (prior, tip, "false", "", "0", "0", "1", False, "Prior-main pins"),  # pin differs from head without recovery
            (prior, tip, "true", "", "0", "0", "0", True, ""),             # explicit prior-main recovery, tooling unchanged
            (prior, prior, "true", "", "0", "0", "1", False, "tooling changed on main"),  # recovery: tooling moved on
            (prior, prior, "true", "", "0", "0", "128", False, "tooling changed on main"),  # unreadable diff fails closed
            (prior, tip, "true", "", "2", "0", "0", False, ""),            # fetching main failed
            (prior, prior, "false", "", "0", "1", "0", False, "not an ancestor of origin/main"),  # head off main
            (prior, prior, "true", "", "0", "1", "0", False, "not an ancestor of origin/main"),   # recovery head off main
            (prior, tip, "false", "1@sha256:" + "c" * 64, "0", "1", "1", True, ""),  # reviewed runs have their own qualifier
        ):
            with self.subTest(source=source, workflow=workflow, recovery=recovery, plan=bool(plan),
                              fetch=fetch, ancestor=ancestor, diff=diff):
                result = subprocess.run(
                    ["bash", "-e", "-c", git + sha_step["run"]], capture_output=True, text=True, timeout=10,
                    env={"GITHUB_WORKSPACE": ".", "GITHUB_ENV": "/dev/stdout", "WORKFLOW_REF": "refs/heads/main",
                         "SOURCE_SHA": source, "GITHUB_SHA": workflow, "REVIEWED_PLAN": plan,
                         "RECOVER_PRIOR_SHA": recovery, "FETCH_STATUS": fetch, "HEAD_ANCESTOR_STATUS": ancestor,
                         "DIFF_STATUS": diff},
                )
                self.assertEqual(result.returncode == 0, allowed, result.stdout + result.stderr)
                self.assertEqual(f"DEPLOY_SHA={source}" in result.stdout, allowed)
                if needle:
                    self.assertIn(needle, result.stderr)

    def test_plain_admission_survives_any_main_advance_with_real_git(self):
        """Real git, run from wrangler/ like the job: no main advance fails a queued plain run."""
        import subprocess
        import tempfile

        deploy = self.workflows["deploy-staging.yml"]["jobs"]["deploy"]
        admit = next(s for s in deploy["steps"] if s.get("name") == "Deploy SHA must be exact and reachable from main")["run"]
        self.assertEqual(deploy["defaults"]["run"]["working-directory"], "wrangler")
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            env = {"PATH": os.environ["PATH"], "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": str(root / "gitconfig"),
                   "GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@example.invalid",
                   "GIT_COMMITTER_NAME": "t", "GIT_COMMITTER_EMAIL": "t@example.invalid"}

            def git(cwd, *args):
                return subprocess.run(["git", *args], cwd=cwd, env=env, check=True, capture_output=True,
                                      text=True, timeout=30).stdout.strip()

            origin, work = root / "origin", root / "work"
            origin.mkdir()
            git(origin, "init", "-b", "main")
            names = ("wrangler/w", "scripts/s", ".github/g", "crates/c", "docs/d", "Dockerfile", "Cargo.lock")
            for name in names:
                (origin / name).parent.mkdir(parents=True, exist_ok=True)
                (origin / name).write_text("base\n")
            git(origin, "add", "-A")
            git(origin, "commit", "-m", "base")
            head = git(origin, "rev-parse", "HEAD")
            git(root, "clone", str(origin), str(work))
            git(work, "checkout", "--detach", head)

            def admit_plain(recovery="false"):
                return subprocess.run(
                    ["bash", "-e", "-c", "python3() { return 0; }\n" + admit], cwd=work / "wrangler",
                    capture_output=True, text=True, timeout=30,
                    env=env | {"GITHUB_WORKSPACE": str(work), "GITHUB_ENV": str(root / "env"), "GITHUB_SHA": head,
                               "SOURCE_SHA": head, "WORKFLOW_REF": "refs/heads/main", "RECOVER_PRIOR_SHA": recovery,
                               "REVIEWED_PLAN": ""})

            self.assertEqual(admit_plain().returncode, 0)  # head is still main
            for name in ("crates/c", "docs/d"):  # a recovery run tolerates only inert advances
                (origin / name).write_text("changed\n")
                git(origin, "commit", "-qam", f"change {name}")
            inert = admit_plain("true")
            self.assertEqual(inert.returncode, 0, inert.stderr)
            for name in names:
                with self.subTest(advanced=name):
                    (origin / name).write_text(f"plain {name}\n")
                    git(origin, "commit", "-qam", f"change {name}")
                    admitted = admit_plain()
                    self.assertEqual(admitted.returncode, 0, admitted.stderr)
                    self.assertNotIn("superseded", admitted.stderr)
            self.assertEqual((root / "env").read_text().splitlines()[-1], f"DEPLOY_SHA={head}")
            refused = admit_plain("true")  # tooling paths moved: a stale recovery head needs a fresh dispatch
            self.assertNotEqual(refused.returncode, 0)
            self.assertIn("tooling changed on main", refused.stderr)

    def test_plain_dispatch_runs_the_history_guard_only_without_reviewed_plan_or_recovery(self):
        import subprocess

        steps = self.workflows["deploy-staging.yml"]["jobs"]["deploy"]["steps"]
        sha_step = next(s for s in steps if s.get("name") == "Deploy SHA must be exact and reachable from main")
        self.assertEqual(sha_step["env"]["GH_TOKEN"], "${{ github.token }}")
        self.assertEqual(sha_step["run"].count("staging_plain_pin_guard.py"), 1)
        git = """git() { case "$*" in 'rev-parse HEAD') printf '%s\\n' "$SOURCE_SHA" ;; *) return 0 ;; esac; }
python3() { printf 'guard %s\\n' "$*"; return "$GUARD_STATUS"; }
"""
        sha = "a" * 40
        for plan, recovery, status, ran, allowed in (
            ("", "false", "0", True, True),
            ("", "false", "1", True, False),      # a stale pin behind the latest success is refused
            ("", "true", "1", False, True),       # recovery carries its own tooling-identity rule
            ("1@sha256:" + "c" * 64, "false", "1", False, True),  # the reviewed qualifier is unchanged
        ):
            with self.subTest(plan=bool(plan), recovery=recovery, status=status):
                result = subprocess.run(
                    ["bash", "-e", "-c", git + sha_step["run"]], capture_output=True, text=True, timeout=10,
                    env={"GITHUB_WORKSPACE": ".", "GITHUB_ENV": "/dev/stdout", "WORKFLOW_REF": "refs/heads/main",
                         "SOURCE_SHA": sha, "GITHUB_SHA": sha, "REVIEWED_PLAN": plan,
                         "RECOVER_PRIOR_SHA": recovery, "GUARD_STATUS": status})
                self.assertEqual(result.returncode == 0, allowed, result.stdout + result.stderr)
                self.assertEqual("guard ../tooling/scripts/staging_plain_pin_guard.py" in result.stdout, ran)
                self.assertEqual(f"DEPLOY_SHA={sha}" in result.stdout, allowed)

    def test_deploy_identity_follows_the_pin(self):
        staging = self.workflows["deploy-staging.yml"]
        self.assertEqual(staging_deploy_identity_errors(staging), [])

        def sha_step(w):
            return next(step for step in w["jobs"]["deploy"]["steps"]
                        if step.get("name") == "Deploy SHA must be exact and reachable from main")

        def prepare_step(w):
            return next(step for step in w["jobs"]["deploy"]["steps"]
                        if step.get("name") == "Snapshot staging identity and generate per-deploy image provenance")

        def step_by_id(w, step_id):
            return next(step for step in w["jobs"]["deploy"]["steps"]
                        if step.get("id") == step_id)

        mutations = {
            "identity export dropped": lambda w: sha_step(w)
                .__setitem__("run", "\n".join(line for line in sha_step(w)["run"].splitlines()
                                             if "DEPLOY_SHA" not in line)),
            "prepare stamps the head": lambda w: prepare_step(w)["env"]
                .__setitem__("STAGING_SOURCE_SHA", "${{ github.sha }}"),
            "prepare overrides the reserved workflow SHA": lambda w: prepare_step(w)["env"]
                .__setitem__("GITHUB_SHA", "${{ env.DEPLOY_SHA }}"),
            "prepare drops the recovery opt-in": lambda w: prepare_step(w)["env"]
                .__setitem__("ROLLBACK_REHEARSAL_PREPARE",
                             ROLLBACK_REHEARSAL_PREPARE.replace("inputs.recover_prior_sha && ", "")),
            "prepare reads tooling config": lambda w: prepare_step(w)
                .__setitem__("run", prepare_step(w)["run"].replace(
                    "--config wrangler.toml", "--config ../tooling/wrangler/wrangler.toml")),
            "deploy message stamps the head": lambda w: step_by_id(w, "deploy")["with"]
                .__setitem__("command", step_by_id(w, "deploy")["with"]["command"]
                             .replace("${{ env.DEPLOY_SHA }}", "${{ github.sha }}")),
            "ownership actor stamps the head": lambda w: step_by_id(w, "takeover")["env"]
                .__setitem__("OWNERSHIP_ACTOR", "github-actions:${{ github.run_id }}:${{ github.sha }}"),
            "promotion gate stamps the head": lambda w: step_by_id(w, "error_rate_gate")["env"]
                .__setitem__("SHA", "${{ github.sha }}"),
            "rollback actor stamps the head": lambda w: step_by_id(w, "auto_rollback")["env"]
                .__setitem__("ROLLBACK_ACTOR", "github-actions:${{ github.run_id }}:${{ github.sha }}"),
            "second head reader": lambda w: prepare_step(w)["env"]
                .__setitem__("EXTRA_SHA", "${{ github.sha }}"),
        }
        for label, mutate in mutations.items():
            with self.subTest(label):
                changed = deepcopy(self.workflows)
                mutate(changed["deploy-staging.yml"])
                self.assertTrue(
                    staging_deploy_identity_errors(changed["deploy-staging.yml"])
                    or staging_pinned_sha_errors(changed),
                    label,
                )
                self.assertTrue(workflow_policy_errors(changed), label)

    def test_staging_trigger_is_dispatch_only(self):
        staging = self.workflows["deploy-staging.yml"]
        self.assertEqual(set(staging["on"]), {"workflow_dispatch"})
        dispatch = staging["on"]["workflow_dispatch"]
        self.assertEqual(set(dispatch), {"inputs"})
        self.assertEqual(set(dispatch["inputs"]), {
            "release_fence", "inject_gateway_failure", "inject_error_rate_spike",
            "inject_voice_stall", "inject_unpaired_disconnect", "recover_prior_sha", "sha", "verify_automod_preview",
            "recovery_mode", "recovery_pair", "reviewed_plan",
        })
        self.assertEqual(dispatch["inputs"]["sha"]["default"], "")
        self.assertEqual(dispatch["inputs"]["recover_prior_sha"]["default"], "false")
        self.assertEqual(staging_dispatch_errors(staging), [])
        mutations = {
            "push": lambda on: on.update({"push": {"branches": ["main"]}}),
            "schedule": lambda on: on.update({"schedule": [{"cron": "0 0 * * *"}]}),
            "reusable": lambda on: on.update({"workflow_call": {}}),
            "alternate trigger": lambda on: on.update({"workflow_run": {"workflows": ["check"]}}),
            "missing input": lambda on: on["workflow_dispatch"]["inputs"].pop("sha"),
            "extra dispatch field": lambda on: on["workflow_dispatch"].update({"other": True}),
            "required boolean": lambda on: on["workflow_dispatch"]["inputs"]["release_fence"].update({"required": True}),
            "recovery by default": lambda on: on["workflow_dispatch"]["inputs"]["recover_prior_sha"].update({"default": "true"}),
            "extra sha field": lambda on: on["workflow_dispatch"]["inputs"]["sha"].update({"options": ["main"]}),
            "preview by default": lambda on: on["workflow_dispatch"]["inputs"]["verify_automod_preview"].update({"default": "true"}),
            "nonempty sha default": lambda on: on["workflow_dispatch"]["inputs"]["sha"].update({"default": "main"}),
            "reviewed plan by default": lambda on: on["workflow_dispatch"]["inputs"]["reviewed_plan"].update({"default": "13"}),
        }
        for label, mutate in mutations.items():
            with self.subTest(label=label):
                workflows = deepcopy(self.workflows)
                mutate(workflows["deploy-staging.yml"]["on"])
                self.assertTrue(staging_dispatch_errors(workflows["deploy-staging.yml"]), label)
                self.assertTrue(workflow_policy_errors(workflows))

    def test_step_level_skip_is_not_a_deploy(self):
        # Neutering the live job step-by-step would report success without
        # deploying, which the production guard would then accept as a
        # successful staging run. Any step-level static disable fails closed.
        workflows = deepcopy(self.workflows)
        job = workflows["deploy-staging.yml"]["jobs"]["deploy"]
        for step in job["steps"]:
            step["if"] = STATIC_FALSE
        self.assertTrue(workflow_policy_errors(workflows))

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

    def test_music_lyrics_use_one_default_off_setting_per_environment(self):
        value = "${{ vars.TWO_MUSIC_LYRICS_ENABLED == '1' && '1' || '0' }}"
        music = self.workflows["deploy-music-production.yml"]["jobs"]
        for environment in ("staging", "production"):
            bot = self.workflows[f"deploy-{environment}.yml"]["jobs"]["deploy" if environment == "staging" else "production"]
            self.assertEqual(bot["environment"], environment)
            bot_deploy = next(step for step in bot["steps"] if step.get("name") == f"Deploy to {environment}")
            self.assertIn(f"--var TWO_MUSIC_LYRICS_ENABLED:{value}", bot_deploy["with"]["command"])
            self.assertEqual(music[environment]["environment"], environment)
            music_deploy = next(step for step in music[environment]["steps"] if step.get("name") == "Deploy")
            self.assertEqual(music_deploy["env"]["MUSIC_LYRICS"], value)
            self.assertIn('--var "TWO_MUSIC_LYRICS_ENABLED:$MUSIC_LYRICS"', music_deploy["run"])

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
        saturation = deploys[0]["run"]
        self.assertIn("secrets.MUSIC_STAGING_RESERVED01_TOKEN", deploys[0]["env"]["POOL3_RESERVED01_TOKEN"])
        self.assertIn("secrets.MUSIC_STAGING_S3_TOKEN", deploys[0]["env"]["POOL3_S3_TOKEN"])
        self.assertNotIn("MUSIC_BOT_TOKEN_3", deploys[0]["env"])
        self.assertIn('MUSIC_BOT_TOKEN_3=disarmed', saturation)
        self.assertLess(saturation.index(".code == 10065"), saturation.index("wrangler deploy"))
        self.assertLess(saturation.index('start_pool_listener "$s3_listener_token"'), saturation.index("/smoke?receive=2"))
        self.assertIn('"${rooms[1]}" "$scratch/listener-2" < "$scratch/receipt"', saturation)
        self.assertLess(deploys[0]["run"].index('grep -c \'"music listener ready"\') -gt 0 ]] && break'), deploys[0]["run"].index("for (( join = 1;"))
        self.assertIn('music_gate.py "$JOINS" "$scratch/listener"', deploys[0]["run"])
        armed = deploys[0]["run"]
        self.assertLess(armed.index("unset MUSIC_BOT_TOKEN_1 MUSIC_BOT_TOKEN_2"), armed.index("held=$(gh api"))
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

    def test_retargeting_known_job_fails(self):
        for change in ({"environment": "staging"}, {"uses": "./.github/workflows/deploy-staging.yml"},
                       {"steps": [{"run": 'curl "$STAGING_WORKER_URL/readyz"'}]},
                       {"steps": [{"uses": "cloudflare/wrangler-action@pinned"}]}):
            with self.subTest(change=change):
                workflows = deepcopy(self.workflows)
                workflows["check.yml"]["jobs"]["worker"].update(change)
                self.assertTrue(workflow_policy_errors(workflows))

    def test_reusable_call_cannot_be_retargeted(self):
        for target in ("./.github/workflows/deploy-staging.yml", "./.github/workflows/deploy-production.yml",
                       "org/repo/.github/workflows/pipeline-benchmark.yml@main"):
            with self.subTest(target=target):
                workflows = deepcopy(self.workflows)
                workflows["nightly.yml"]["jobs"]["pipeline-benchmark"]["uses"] = target
                self.assertTrue(workflow_policy_errors(workflows))

    def test_shared_reusable_call_cannot_revert_to_previous_pin(self):
        previous = {
            ("test-guard.yml", "test-guard"): "3fffeb9f9465f371763fcc3c789ed4baefe38f95",
            ("review-rules.yml", "review-rules"): "63699075b492914c137281acffd4c89e51cc1c4c",
        }
        for (name, job_id), sha in previous.items():
            with self.subTest(workflow=name):
                workflows = deepcopy(self.workflows)
                job = workflows[name]["jobs"][job_id]
                job["uses"] = job["uses"].rsplit("@", 1)[0] + "@" + sha
                self.assertTrue(workflow_policy_errors(workflows))

    def test_reusable_calls_inventory_is_complete(self):
        # Deliberately independent of REUSABLE_CALLS: deleting an entry
        # must not delete its oracle.
        self.assertEqual(REUSABLE_CALLS, {("nightly.yml", "pipeline-benchmark"): "./.github/workflows/pipeline-benchmark.yml",
                                          ("check.yml", "supply-chain"): "./.github/workflows/sbom.yml",
                                          ("release.yml", "release-sbom"): "./.github/workflows/sbom.yml",
                                          ("deploy-staging.yml", "voice-synthetic"): "./.github/workflows/voice-synthetic.yml",
                                          ("deploy-production.yml", "soak"): "./.github/workflows/staging-soak.yml",
                                          ("deploy-production.yml", "release-recover"): "./.github/workflows/deploy-production-recovery.yml",
                                          ("deploy-production.yml", "release-reconcile"): "./.github/workflows/deploy-production-interrupted.yml",
                                          (STAGING_SOAK, "voice"): "./.github/workflows/voice-synthetic.yml",
                                          ("voice-rest-measurement.yml", "voice-first"): "./.github/workflows/voice-synthetic.yml",
                                          ("voice-rest-measurement.yml", "voice-second"): "./.github/workflows/voice-synthetic.yml",
                                          ("deploy-staging.yml", "help-embed-synthetic"): "./.github/workflows/help-embed-synthetic.yml",
                                          ("test-guard.yml", "test-guard"): "TogetherWeOwn/.github/.github/workflows/test-guard.yml@8059ac2b121b63443db656b1e10e927b8af8133c",
                                          ("review-rules.yml", "review-rules"): "TogetherWeOwn/.github/.github/workflows/review-rules.yml@8059ac2b121b63443db656b1e10e927b8af8133c",
                                          ("check.yml", "nextest"): "./.github/workflows/reusable-rust-nextest.yml",
                                          ("supply-chain.yml", "pr-size-gate"): f"TogetherWeOwn/.github/.github/workflows/pr-size-gate.yml@{PR_SIZE_ORG_SHA}",
                                          ("pr-size.yml", "pr-size-weekly"): f"TogetherWeOwn/.github/.github/workflows/pr-size-weekly.yml@{PR_SIZE_ORG_SHA}"})
        for (name, job_id), expected_uses in REUSABLE_CALLS.items():
            with self.subTest(workflow=name, job=job_id):
                job = self.workflows[name]["jobs"].get(job_id, {})
                self.assertEqual(job.get("uses"), expected_uses)

    def test_reusable_call_cannot_be_removed(self):
        # Replacing a caller with an ordinary ubuntu-latest job keeps the
        # job inventory intact while evading the ref checks, which only
        # fire when `uses` is present.
        for name, job_id in REUSABLE_CALLS:
            with self.subTest(workflow=name, job=job_id):
                workflows = deepcopy(self.workflows)
                workflows[name]["jobs"][job_id] = {"runs-on": "ubuntu-latest",
                                                   "steps": [{"run": "echo stub"}]}
                self.assertTrue(workflow_policy_errors(workflows))
        workflows = deepcopy(self.workflows)
        del workflows["supply-chain.yml"]["jobs"]["pr-size-gate"]
        self.assertTrue(workflow_policy_errors(workflows))

    def test_pr_size_activation_conditions_are_pinned(self):
        jobs = self.workflows["supply-chain.yml"]["jobs"]
        self.assertEqual(jobs["pr-size-gate"]["if"], PR_SIZE_JOB_IF)
        workflows = deepcopy(self.workflows)
        workflows["supply-chain.yml"]["jobs"]["pr-size-gate"]["if"] = "${{ false }}"
        self.assertTrue(workflow_policy_errors(workflows))

    def test_pr_size_one_runner_keeps_labeling_and_required_verdict(self):
        jobs = self.workflows["supply-chain.yml"]["jobs"]
        self.assertEqual(jobs["pr-size-gate"]["name"], "pr-size-gate")
        self.assertEqual(jobs["pr-size-gate"]["with"], {
            "runs-on": PR_SIZE_GATE_RUNNER_INPUT,
            "pr-number": "${{ inputs.pr_number || '' }}",
            "advisory-label": "true",
            "exclude-extra": "migrations.lock",
        })
        # The reusable declares a boolean. BaseLoader reads quoted strings
        # and YAML booleans alike as strings.
        source = (ROOT / ".github/workflows/supply-chain.yml").read_text()
        gate_inputs = yaml.safe_load(source)["jobs"]["pr-size-gate"]["with"]
        self.assertIs(gate_inputs["advisory-label"], True)
        for updates, error in (
            ({"with": {**jobs["pr-size-gate"]["with"], "advisory-label": "false"}},
             "required job name or caller inputs changed"),
            ({"name": "size advisory"}, "required job name or caller inputs changed"),
            ({"needs": "pr-size-weekly"}, "required verdict must stay independent"),
            ({"continue-on-error": "true"}, "required verdict must stay independent"),
        ):
            with self.subTest(updates=updates):
                workflows = deepcopy(self.workflows)
                workflows["supply-chain.yml"]["jobs"]["pr-size-gate"].update(updates)
                self.assertIn(f"supply-chain.yml:pr-size-gate: {error}", workflow_policy_errors(workflows))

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

    def test_pr_size_gate_uses_distinct_groups_for_pull_requests_and_reviews(self):
        workflow = self.workflows["supply-chain.yml"]
        template = workflow["concurrency"]["group"]
        groups = {}
        for event in ("pull_request", "pull_request_review"):
            context = {
                "github.workflow": workflow["name"],
                "github.event_name": event,
                "github.event.pull_request.number": "42",
                "github.event.pull_request.head.sha": "a" * 40,
            }
            groups[event] = re.sub(
                r"\$\{\{\s*(.*?)\s*\}\}",
                lambda match: next(context[key] for key in match[1].split(" || ") if context.get(key)),
                template,
            )
        self.assertNotEqual(groups["pull_request"].casefold(), groups["pull_request_review"].casefold())

    def test_pr_gate_cancels_only_in_progress_pull_request_runs(self):
        # pr-evidence keeps its main-push supersede group, pinned in test_pr_evidence_merge_attempt.
        for name in ("supply-chain", "review-rules"):
            with self.subTest(workflow=name):
                self.assertEqual(self.workflows[f"{name}.yml"]["concurrency"], {
                    "group": name + "-${{ github.event_name }}-${{ github.event.pull_request.number || github.run_id }}",
                    "cancel-in-progress": "${{ github.event_name == 'pull_request' }}",
                })

    def test_pr_size_gate_rechecks_on_grants_and_revocations(self):
        triggers = self.workflows["supply-chain.yml"]["on"]
        self.assertCountEqual(triggers["pull_request"]["types"], [
            "opened", "edited", "synchronize", "reopened", "ready_for_review", "labeled", "unlabeled",
        ])
        self.assertCountEqual(triggers["pull_request_review"]["types"], ["submitted", "dismissed"])
        self.assertNotIn("pull_request", self.workflows["pr-size.yml"]["on"])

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

    def test_production_recovery_callers_bind_only_required_environment_secrets(self):
        production = self.workflows["deploy-production.yml"]
        self.assertEqual(production_errors(production), [])
        self.assertEqual(cloudflare_environment_errors(self.workflows), [])
        for job_id, callee in (("release-recover", "deploy-production-recovery.yml"),
                               ("release-reconcile", "deploy-production-interrupted.yml")):
            job = production["jobs"][job_id]
            binding = job["secrets"]
            self.assertEqual(self.workflows[callee]["on"]["workflow_call"]["secrets"],
                             {name: {"required": "true"} for name in binding})
            for replacement in ({**binding, "EXTRA": "${{ secrets.EXTRA }}"}, "inherit", {}):
                with self.subTest(job=job_id, replacement=replacement):
                    workflow = deepcopy(production)
                    workflow["jobs"][job_id]["secrets"] = replacement
                    self.assertIn(
                        f"deploy-production.yml:{job_id}: must pass only the four named recovery Environment secrets",
                        production_errors(workflow))
            rejected = (
                ("foreign-copy", job),
                (job_id, {**job, "uses": "./.github/workflows/foreign.yml"}),
                (job_id, {**job, "secrets": {**binding, "EXTRA": "${{ secrets.EXTRA }}"}}),
                (job_id, {**job, "env": {"TOKEN": "${{ secrets.CLOUDFLARE_API_TOKEN }}"}}),
            )
            for changed_id, changed_job in rejected:
                with self.subTest(job=changed_id, changed=changed_job):
                    workflows = {"deploy-production.yml": {"jobs": {changed_id: changed_job}}}
                    self.assertTrue(cloudflare_environment_errors(workflows))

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

    def test_production_route_is_automatic_or_dispatch_and_gated(self):
        production = self.workflows["deploy-production.yml"]
        self.assertEqual(production_errors(production), [])
        self.assertEqual(production["jobs"]["production"]["environment"], "production")
        refusal = production["jobs"]["production"]["steps"][0]
        self.assertEqual(refusal["if"], "github.run_attempt != 1 && env.MODE != 'rollback' && env.ALLOW_UNSTAGED != 'true'")
        self.assertIn("fresh dispatch", refusal["run"])

        def mutated(change):
            workflow = deepcopy(production)
            workflow["jobs"]["soak"] = soak_view(self.workflows)
            change(workflow)
            return production_errors(workflow)

        self.assertEqual(mutated(lambda w: None), [])
        checkout_error = "deploy-production.yml:soak: tooling must come from the workflow head without persisted credentials"
        for option, value in (("ref", "refs/heads/main"), ("persist-credentials", "true"),
                              ("fetch-depth", "2"), ("sparse-checkout-cone-mode", "true"),
                              ("sparse-checkout", "/wrangler/scripts/staging-use-pipeline.mjs\n")):
            with self.subTest(checkout_option=option):
                self.assertIn(checkout_error, mutated(
                    lambda w: w["jobs"]["soak"]["steps"][0]["with"].update({option: value})))
        self.assertIn(checkout_error, mutated(
            lambda w: w["jobs"]["soak"]["steps"][0].update({"uses": "actions/checkout@main"})))

        for trigger in ("push", "pull_request", "schedule", "workflow_run", "workflow_call"):
            with self.subTest(trigger=trigger):
                self.assertTrue(mutated(lambda w, t=trigger: w["on"].update({t: ""})))
        for key, value in (("environment", None), ("environment", "staging"), ("needs", None),
                           ("needs", "other"), ("if", "${{ always() }}")):
            with self.subTest(job_key=key, value=value):
                def change(w, key=key, value=value):
                    job = w["jobs"]["production"]
                    if value is None:
                        job.pop(key, None)
                    else:
                        job[key] = value
                self.assertTrue(mutated(change))
        for step in ({"run": "npx wrangler deploy"}, {"uses": "cloudflare/wrangler-action@pinned"},
                     {"run": 'curl "$PRODUCTION_WORKER_URL/readyz"'}):
            with self.subTest(guard_step=step):
                self.assertTrue(mutated(lambda w, s=step: w["jobs"]["guard"]["steps"].append(s)))
        for label, change in {
            "workflow-level concurrency": lambda w: w.update(
                {"concurrency": {"group": "deploy-production", "cancel-in-progress": False}}),
            "staged retry replacing a pending rollback": lambda w: w["jobs"]["production"]["concurrency"].update(group="deploy-production"),
            "production without the lane": lambda w: w["jobs"]["production"].pop("concurrency"),
            "soak holding the lane": lambda w: w["jobs"]["soak"].update(
                {"concurrency": {"group": "deploy-production", "cancel-in-progress": False}}),
            "production skipping the recheck": lambda w: w["jobs"]["production"].__setitem__(
                "needs", ["guard", "soak", "schema-gate", "roles-gate"]),
            "recheck without the soak": lambda w: w["jobs"]["recheck"].__setitem__("needs", "guard"),
            "recheck before the gates": lambda w: w["jobs"]["recheck"].__setitem__(
                "needs", ["guard", "soak"]),
            "production deploying past a failed soak": lambda w: w["jobs"]["production"].__setitem__(
                "if", w["jobs"]["production"]["if"].replace(
                    " && (needs.soak.result == 'success' || needs.soak.result == 'skipped')", "")),
            "automatic run without a fresh recheck": lambda w: w["jobs"]["production"].__setitem__(
                "if", w["jobs"]["production"]["if"].replace(
                    "(needs.guard.outputs.auto != 'true' && needs.recheck.result == 'skipped')",
                    "needs.recheck.result == 'skipped'")),
            "production deploying after cancel": lambda w: w["jobs"]["production"].__setitem__(
                "if", w["jobs"]["production"]["if"].replace("!cancelled()", "always()")),
            "recheck ignoring operator dispatches": lambda w: w["jobs"]["recheck"]["steps"][0].__setitem__(
                "run", w["jobs"]["recheck"]["steps"][0]["run"].replace(
                    "actions/workflows/deploy-production.yml/runs", "")),
            "recheck without the runs permission": lambda w: w["jobs"]["recheck"]["permissions"].pop(
                "actions"),
            "soak without the guard": lambda w: w["jobs"]["soak"].__setitem__("needs", "recheck"),
            "split staging soak lock": lambda w: w["jobs"]["soak"]["concurrency"].update({"group": "other-staging"}),
            "soak cancels active use": lambda w: w["jobs"]["soak"]["concurrency"].update({"cancel-in-progress": "true"}),
            "unbound soak SHA": lambda w: w["jobs"]["soak"]["steps"][2]["env"].pop("STAGING_USE_EXPECTED_SHA"),
            "soak budget extended": lambda w: w["jobs"]["soak"]["steps"][2]["env"].update({"STAGING_USE_MINUTES": "360"}),
            "soak skips fresh interval": lambda w: w["jobs"]["soak"]["steps"][4].update({"if": "false"}),
            "soak changes original expiry": lambda w: w["jobs"]["soak"]["steps"][4]["env"].update({"STAGING_USE_EXPIRES_AT": "1"}),
            "measurement gains lifecycle token": lambda w: w["jobs"]["soak"]["steps"][5]["env"].update({"OWNERSHIP_CONTROL_TOKEN": "${{ secrets.STAGING_OWNERSHIP_CONTROL_TOKEN }}"}),
            "baseline becomes optional": lambda w: w["jobs"]["soak"]["steps"][5].__setitem__("run",
                w["jobs"]["soak"]["steps"][5]["run"].replace('--baseline-counters "$RUNNER_TEMP/staging-soak-baseline.json"', '')),
            "soak ignores release failure": lambda w: w["jobs"]["soak"]["steps"][7].update({"continue-on-error": "true"}),
            "soak cancels without release": lambda w: w["jobs"]["soak"]["steps"][7].pop("if"),
            "soak loses cleanup evidence": lambda w: w["jobs"]["soak"]["steps"][8]["with"].update({"path": "other.json"}),
            "publisher accepts skipped soak": lambda w: w["jobs"]["staging-soak-evidence"].update({"if": "always()"}),
            "publisher gains live authority": lambda w: w["jobs"]["staging-soak-evidence"]["steps"][0]["env"].update({"TOKEN": "${{ secrets.STAGING_OWNERSHIP_CONTROL_TOKEN }}"}),
            "guard without the auto output": lambda w: w["jobs"]["guard"]["outputs"].pop("auto"),
            "guard loses cutover hold": lambda w: w["jobs"]["guard"]["steps"][0]["env"].pop(
                "CUTOVER_HOLD"),
        }.items():
            with self.subTest(lane=label):
                self.assertTrue(mutated(change))
        with self.subTest(guard="environment"):
            self.assertTrue(mutated(lambda w: w["jobs"]["guard"].update({"environment": "production"})))
        for pin in ('status="success"', "deploy-staging.yml/runs", '"required_reviewers"',
                      '"User-Agent": "two-bot-next-production-rollout/1.0"',
                      "urllib.request.Request("):
            with self.subTest(dropped=pin):
                def drop(w, pin=pin):
                    for step in w["jobs"]["guard"]["steps"]:
                        if "run" in step:
                            step["run"] = step["run"].replace(pin, "")
                self.assertTrue(mutated(drop))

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

    def test_statbot_capture_gates_have_separate_trust_boundaries(self):
        jobs = self.workflows["deploy-production.yml"]["jobs"]
        self.assertEqual(jobs["capture-index"]["environment"], "production-migrate-plan")
        self.assertIn("needs.capture-index.result == 'success'", jobs["production"]["if"])
        budget = self.workflows["pipeline-benchmark.yml"]["jobs"]["capture-budget"]
        self.assertNotIn("environment", budget)
        self.assertNotIn("ref", budget["steps"][0]["with"])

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

    def test_production_claim_checkout_pins_exact_paths(self):
        claim = self.workflows["production-migrate.yml"]["jobs"]["claim"]
        self.assertEqual(production_claim_errors(claim), [])
        paths = claim["steps"][0]["with"]["sparse-checkout"]
        for key, value in (
                ("ref", "${{ inputs.source_sha }}"),
                ("persist-credentials", "true"),
                ("sparse-checkout", "/scripts/\n"),
                ("sparse-checkout", paths.replace("/scripts/worker_container_rollback.py\n", "")),
                ("sparse-checkout", paths + "/scripts/incident_issue.py\n"),
                ("sparse-checkout", None),
                ("sparse-checkout-cone-mode", "true"),
                ("sparse-checkout-cone-mode", None),
                ("fetch-depth", "0")):
            with self.subTest(key=key, value=value):
                changed = deepcopy(claim)
                options = changed["steps"][0]["with"]
                if value is None:
                    del options[key]
                else:
                    options[key] = value
                self.assertEqual(production_claim_errors(changed), [
                    "production-migrate.yml:claim: checkout must pin the "
                    "workflow head and reviewed inputs without persisted credentials",
                ])

    def test_production_migrate_runner_shape_is_pinned(self):
        # Production mirror of the staging runner: same three jobs, same pinned
        # actions, public-hosted runner, pipefail and provenance gates, with
        # production names, environments, secrets and --target production.
        migrate = self.workflows["production-migrate.yml"]
        self.assertEqual(production_migrate_errors(migrate), [])
        self.assertEqual(staging_migrate_errors(self.workflows["staging-migrate.yml"]), [])
        self.assertEqual(workflow_policy_errors(self.workflows), [])

        def mutated(change):
            workflow = deepcopy(migrate)
            change(workflow)
            return production_migrate_errors(workflow)

        for job in ("plan", "claim"):
            with self.subTest(job=job):
                self.assertTrue(mutated(lambda w: w["jobs"][job].update(concurrency={"group": "deploy-production"})))
        self.assertTrue(mutated(lambda w: w["jobs"]["apply"].pop("concurrency")))
        for trigger in ("push", "pull_request", "schedule", "workflow_call"):
            with self.subTest(trigger=trigger):
                self.assertTrue(mutated(lambda w, t=trigger: w["on"].update({t: ""})))
        for missing in ("acl_plan_ref", "plan_manifest_sha256", "plan_run_id",
                        "production_host", "production_database",
                        "production_branch_id"):
            with self.subTest(missing=missing):
                def drop(w, missing=missing):
                    del w["on"]["workflow_dispatch"]["inputs"][missing]
                self.assertTrue(mutated(drop))
        # Staging inputs must not appear on the production workflow.
        for staging_input in ("staging_host", "staging_database", "staging_branch_id"):
            with self.subTest(staging_input=staging_input):
                def add(w, staging_input=staging_input):
                    w["on"]["workflow_dispatch"]["inputs"][staging_input] = {"required": True}
                self.assertTrue(mutated(add))
        with self.subTest(mode="apply-default"):
            def widen(w):
                w["on"]["workflow_dispatch"]["inputs"]["mode"]["default"] = "apply"
            self.assertTrue(mutated(widen))
        with self.subTest(missing="apply-job"):
            def drop(w):
                del w["jobs"]["apply"]
            self.assertTrue(mutated(drop))
        for job_id in ("plan", "apply"):
            for key, value in (("environment", None),
                               ("environment", "staging-migrate-plan"),
                               ("environment", "staging-migrate-apply"),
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
        # Target isolation: the runner flag and host/database flags must be
        # production, never staging; dropping them or swapping them fails.
        with self.subTest(target="missing"):
            def drop_target(w):
                for job in w["jobs"].values():
                    for step in job.get("steps", []):
                        if "--target production" in str(step.get("run", "")):
                            step["run"] = step["run"].replace("--target production", "")
            self.assertTrue(mutated(drop_target))
        for wrong in ("--target staging", "--staging-host", "--staging-database",
                      "--staging-branch-id"):
            with self.subTest(wrong=wrong):
                def widen(w, wrong=wrong):
                    for step in w["jobs"]["plan"]["steps"]:
                        if "tee" in str(step.get("run", "")):
                            step["run"] = step["run"].replace("--production-host", wrong) \
                                if "host" in wrong else step["run"].replace("--target production", wrong)
                self.assertTrue(mutated(widen))
        # Credential split holds for the whole job mapping, including
        # cross-target leaks: a production job never reads a staging binding.
        prod_migrator = "${{ secrets.TWO_BOT_PRODUCTION_MIGRATOR_DATABASE_URL }}"
        prod_plan = "${{ secrets.TWO_BOT_PRODUCTION_PLAN_DATABASE_URL }}"
        staging_migrator = "${{ secrets.TWO_BOT_STAGING_MIGRATOR_DATABASE_URL }}"
        staging_plan = "${{ secrets.TWO_BOT_STAGING_PLAN_DATABASE_URL }}"
        for job_id, wrong_secret in (("plan", prod_migrator), ("apply", prod_plan),
                                     ("plan", staging_migrator), ("plan", staging_plan),
                                     ("apply", staging_migrator), ("apply", staging_plan)):
            with self.subTest(job=job_id, wrong_binding="leak"):
                def leak(w, job_id=job_id, wrong_secret=wrong_secret):
                    w["jobs"][job_id].setdefault("env", {})["LEAK"] = wrong_secret
                self.assertTrue(mutated(leak))
        with self.subTest(plan="no-own-binding"):
            def drop(w):
                job = w["jobs"]["plan"]
                for step in job["steps"]:
                    step.get("env", {}).pop("TWO_BOT_PRODUCTION_PLAN_DATABASE_URL", None)
            self.assertTrue(mutated(drop))
        with self.subTest(apply="no-needs"):
            def drop(w):
                del w["jobs"]["apply"]["needs"]
            self.assertTrue(mutated(drop))
        with self.subTest(environments="swapped"):
            def swap(w):
                w["jobs"]["plan"]["environment"] = "production-migrate-apply"
                w["jobs"]["apply"]["environment"] = "production-migrate-plan"
            self.assertTrue(mutated(swap))
        with self.subTest(apply="no-plan-hash-flag"):
            def drop_hash(w):
                for step in w["jobs"]["apply"]["steps"]:
                    if "--plan-manifest-sha256" in str(step.get("run", "")):
                        step["run"] = step["run"].replace("--plan-manifest-sha256 \"$PLAN_MANIFEST_SHA256\" ", "")
            self.assertTrue(mutated(drop_hash))
        with self.subTest(apply="no-provenance-fetch"):
            def drop_fetch(w):
                w["jobs"]["apply"]["steps"] = [
                    step for step in w["jobs"]["apply"]["steps"]
                    if "download-artifact" not in str(step.get("uses", ""))
                ]
            self.assertTrue(mutated(drop_fetch))
        with self.subTest(apply="no-provenance-path-flag"):
            def drop_path(w):
                for step in w["jobs"]["apply"]["steps"]:
                    if "--plan-manifest-path" in str(step.get("run", "")):
                        step["run"] = step["run"].replace(
                            " --plan-manifest-path producing-plan/production-migrate-manifest.json", "")
            self.assertTrue(mutated(drop_path))
        # Compare shared routing. Each workflow pins its own grants and approval steps.
        staging = self.workflows["staging-migrate.yml"]
        self.assertEqual(set(migrate["jobs"]), set(staging["jobs"]))
        self.assertIn("cargo build -p two-bot-cutover --bin staging-migrate --locked",
                      [step.get("run") for step in migrate["jobs"]["plan"]["steps"]])
        for job_id in ("plan", "claim", "apply"):
            with self.subTest(mirror=job_id):
                prod_job, stag_job = migrate["jobs"][job_id], staging["jobs"][job_id]
                self.assertEqual(prod_job["if"], stag_job["if"])
                self.assertEqual(prod_job.get("runs-on"), stag_job.get("runs-on"))

    def test_staging_rollback_proof_and_alert_checkout_only_their_scripts(self):
        jobs = self.workflows["staging-rollback-drill.yml"]["jobs"]
        for job_id in ("proof", "alert"):
            with self.subTest(job=job_id):
                options = deepcopy(jobs[job_id]["steps"][0]["with"])
                patterns = options.pop("sparse-checkout", "").splitlines()
                self.assertEqual(patterns, [
                    "/scripts/rollback_proof.py",
                    "/scripts/script_intake.py",
                    "/scripts/incident_issue.py",
                ])
                self.assertEqual(options, {
                    "persist-credentials": "false",
                    "fetch-depth": "1",
                    "sparse-checkout-cone-mode": "false",
                })

    def test_staging_rollback_drill_shape_is_pinned(self):
        workflows = self.workflows
        self.assertEqual(staging_rollback_drill_errors(workflows["staging-rollback-drill.yml"]), [])

        def mutate(change):
            copy = deepcopy(workflows["staging-rollback-drill.yml"])
            change(copy)
            return staging_rollback_drill_errors(copy)

        def job(copy):
            return copy["jobs"]["drill"]

        changes = {
            "push trigger": lambda w: w["on"].update({"push": {"branches": ["main"]}}),
            "extra input": lambda w: w["on"]["workflow_dispatch"]["inputs"].update({"force": {"type": "boolean"}}),
            "target default": lambda w: w["on"]["workflow_dispatch"]["inputs"]["target_version"].update(
                {"default": "latest"}),
            "required target blocks daily proof": lambda w: w["on"]["workflow_dispatch"]["inputs"]["target_version"].update(
                {"required": "true"}),
            "cancelling concurrency": lambda w: w["concurrency"].update({"cancel-in-progress": "true"}),
            "own concurrency group": lambda w: w["concurrency"].update({"group": "staging-rollback-drill"}),
            "second job": lambda w: w["jobs"].update({"again": deepcopy(w["jobs"]["drill"])}),
            "production environment": lambda w: job(w).update({"environment": "production"}),
            "no environment": lambda w: job(w).pop("environment"),
            "branch condition removed": lambda w: job(w).pop("if"),
            "any branch": lambda w: job(w).update({"if": "github.ref != ''"}),
            "nonstandard runner": lambda w: job(w).update({"runs-on": "ubuntu-latest-16-cores"}),
            "job-level secret": lambda w: job(w).update({"env": {"T": "${{ secrets.CLOUDFLARE_API_TOKEN }}"}}),
            "wrangler action": lambda w: job(w)["steps"].insert(
                2, {"uses": "cloudflare/wrangler-action@pinned"}),
            "step condition": lambda w: job(w)["steps"][2].update({"if": "always()"}),
            "continue on error": lambda w: job(w)["steps"][2].update({"continue-on-error": "true"}),
            "persisted credentials": lambda w: job(w)["steps"][0]["with"].update({"persist-credentials": "true"}),
            "extra binding": lambda w: job(w)["steps"][2]["env"].update(
                {"X": "${{ secrets.TWO_BOT_STAGING_MIGRATOR_DATABASE_URL }}"}),
            "missing finite-use receipt": lambda w: job(w)["steps"][2]["env"].pop("STAGING_USE_RECEIPT"),
            "misplaced finite-use receipt": lambda w: job(w)["steps"][2]["env"].update(
                {"STAGING_USE_RECEIPT": "${{ github.workspace }}/staging-use.ndjson"}),
            "lost finite-use artifact": lambda w: job(w)["steps"][3]["with"].update(
                {"path": "${{ runner.temp }}/staging-rollback-drill-evidence.json"}),
            "lost drill artifact": lambda w: job(w)["steps"][3]["with"].update(
                {"path": ROLLBACK_DRILL_ENV["STAGING_USE_RECEIPT"]}),
            "lost receipt on failure": lambda w: job(w)["steps"][3].pop("if"),
            "empty receipt accepted": lambda w: job(w)["steps"][3]["with"].update(
                {"if-no-files-found": "warn"}),
            "inline expression": lambda w: job(w)["steps"][2].update(
                {"run": 'python3 scripts/staging_rollback_drill.py --target-version "${{ inputs.target_version }}"'}),
            "forced rollback": lambda w: job(w)["steps"][2].update(
                {"run": 'python3 scripts/staging_rollback_drill.py --target-version "$TARGET_VERSION" --force'}),
            "wrangler command after drill": lambda w: job(w)["steps"][2].update(
                {"run": job(w)["steps"][2]["run"] + "\nwrangler deploy"}),
            "other script": lambda w: job(w)["steps"][2].update(
                {"run": 'python3 scripts/other.py --target-version "$TARGET_VERSION"'}),
        }
        for label, change in changes.items():
            with self.subTest(change=label):
                self.assertTrue(mutate(change))
        # The inventory pin fails closed if the workflow disappears or gains a job.
        missing = deepcopy(workflows)
        del missing["staging-rollback-drill.yml"]
        self.assertTrue(workflow_policy_errors(missing))
        self.assertEqual(workflow_policy_errors(workflows), [])

    def test_on_demand_rollback_proof_is_pinned(self):
        workflow = self.workflows["staging-rollback-drill.yml"]
        self.assertEqual(staging_rollback_drill_errors(workflow), [])
        for label, change in {
            "scheduled staging activation": lambda w: w["on"].update({"schedule": [{"cron": "17 3 * * *"}]}),
            "shared concurrency group": lambda w: w["concurrency"].update({"group": "staging-rollback-proof"}),
            "dispatcher deadlocks staging lane": lambda w: w["jobs"]["proof"].update(
                {"concurrency": {"group": "staging-lifecycle", "cancel-in-progress": False}}),
            "dispatcher reads production secrets": lambda w: w["jobs"]["proof"].update({"environment": "production"}),
            "dispatcher extra bindings": lambda w: w["jobs"]["proof"]["steps"][1]["env"].update({"URL": "production"}),
            "missing sha input": lambda w: w["on"]["workflow_dispatch"]["inputs"].pop("sha"),
            "sha binding changed": lambda w: w["jobs"]["proof"]["steps"][1]["env"].update({"REQUESTED_SHA": "${{ github.sha }}"}),
            "sha argument omitted": lambda w: w["jobs"]["proof"]["steps"][1].update({"run": 'python3 scripts/rollback_proof.py run --evidence "$RUNNER_TEMP/proof.json"'}),
            "extra sha reader": lambda w: w["jobs"]["drill"]["steps"][2]["env"].update({"EXTRA": "${{ inputs.sha }}"}),
            "proof command removed": lambda w: w["jobs"]["proof"]["steps"].pop(1),
            "proof command conditional": lambda w: w["jobs"]["proof"]["steps"][1].update({"if": "false"}),
            "proof failure tolerated": lambda w: w["jobs"]["proof"]["steps"][1].update({"continue-on-error": "true"}),
            "missing evidence": lambda w: w["jobs"]["proof"]["steps"].pop(),
            "receipt skipped on proof failure": lambda w: w["jobs"]["proof"]["steps"][2].pop("if"),
            "upload failure tolerated": lambda w: w["jobs"]["proof"]["steps"][2].update({"continue-on-error": "true"}),
            "missing receipt allowed": lambda w: w["jobs"]["proof"]["steps"][2]["with"].update({"if-no-files-found": "warn"}),
            "rerun shares original artifact name": lambda w: w["jobs"]["proof"]["steps"][2]["with"].update({"name": "staging-rollback-proof"}),
            "existing receipt can be overwritten": lambda w: w["jobs"]["proof"]["steps"][2]["with"].update({"overwrite": "true"}),
            "alert on success": lambda w: w["jobs"]["alert"].update({"if": "always()"}),
            "alert cannot write the incident issue": lambda w: w["jobs"]["alert"]["permissions"].pop("issues"),
            "alert reads an environment": lambda w: w["jobs"]["alert"].update({"environment": "synthetic-alerts"}),
            "manual drill loses lane": lambda w: w["jobs"]["drill"].pop("concurrency"),
        }.items():
            changed = deepcopy(workflow)
            change(changed)
            with self.subTest(label=label):
                self.assertTrue(staging_rollback_drill_errors(changed))
        digest_jobs = self.workflows["daily-digest.yml"]["jobs"]
        self.assertNotIn("rollback-proof-watch", digest_jobs)
        self.assertFalse(any(
            "rollback_proof.py watch" in str(step.get("run") or "")
            for job in digest_jobs.values() for step in job.get("steps", [])
        ))
        changed = deepcopy(self.workflows["daily-digest.yml"])
        changed["jobs"]["rollback-proof-watch"] = {"steps": [{"run": "python3 scripts/rollback_proof.py watch"}]}
        self.assertTrue(daily_digest_errors(changed))
        spec = importlib.util.spec_from_file_location("rollback_proof", ROOT / "scripts/rollback_proof.py")
        proof = importlib.util.module_from_spec(spec)
        with patch.object(sys, "path", [str(ROOT / "scripts"), *sys.path]):
            spec.loader.exec_module(proof)
        deploy = self.workflows["deploy-staging.yml"]["jobs"]["deploy"]
        self.assertEqual(deploy["name"], "wrangler deploy + intended rollout gate")
        expected_steps = {
            "Snapshot the pre-deploy rollback state": "success",
            "Deploy to staging": "success",
            "Verify exact new rollout and serving Worker/container readiness": "success",
            "Gate promotion on REST 5xx error rate": "failure",
            "Auto-roll back Worker version and container image": "success",
            "Upload the rollout evidence": "success",
        }
        self.assertEqual(proof.REQUIRED_STEPS, expected_steps)
        self.assertTrue(set(expected_steps) <= {s.get("name") for s in deploy["steps"]})
        worker_steps = self.workflows["check.yml"]["jobs"]["worker"]["steps"]
        covering = [s for s in worker_steps if "test_rollback_proof.py" in str(s.get("run") or "")]
        self.assertEqual(len(covering), 1)
        self.assertNotIn("if", covering[0])

    def test_staging_worker_drill_checkout_only_materializes_runtime_files(self):
        workflow = self.workflows["staging-rollback-drill.yml"]
        self.assertEqual(staging_rollback_drill_errors(workflow), [])
        for label, update in {
            "full checkout": {"sparse-checkout": ""},
            "missing cleanup helper": {"sparse-checkout": ROLLBACK_DRILL_CHECKOUT["sparse-checkout"].replace(
                "/wrangler/scripts/staging-use.mjs\n", "")},
            "extra directory": {"sparse-checkout": ROLLBACK_DRILL_CHECKOUT["sparse-checkout"] + "/docs/\n"},
            "cone mode": {"sparse-checkout-cone-mode": "true"},
        }.items():
            with self.subTest(checkout=label):
                changed = deepcopy(workflow)
                changed["jobs"]["drill"]["steps"][0]["with"].update(update)
                self.assertIn("staging-rollback-drill.yml:drill: must check out only the pinned runtime files",
                              staging_rollback_drill_errors(changed))

    def test_staging_worker_drill_runs_from_sparse_checkout(self):
        drill = self.workflows["staging-rollback-drill.yml"]["jobs"]["drill"]
        patterns = drill["steps"][0]["with"]["sparse-checkout"].splitlines()
        runtime_paths = [pattern.removeprefix("/") for pattern in patterns]
        # The isolated subprocess needs only the checked-out runtime and these
        # offline fixtures. It cannot import from the full repository.
        fixtures = (
            "scripts/staging_cloudflare_fixture.py",
            "scripts/test_staging_drill_use.py",
            "scripts/test_staging_rollback_drill.py",
        )
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for path in (*runtime_paths, *fixtures):
                relative = Path(path)
                self.assertFalse(relative.is_absolute() or ".." in relative.parts, path)
                dest = root / relative
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_bytes((ROOT / relative).read_bytes())
            env = {"PATH": os.environ.get("PATH", os.defpath)}
            # The Python fixture fakes the staging-use subprocess transports.
            # Import their actual ESM entry points here to exercise the loader.
            commands = (
                ["node", "--input-type=module", "-e",
                 "globalThis.fetch = () => { throw new Error('offline fixture'); }; "
                 "await import('./wrangler/scripts/staging-use.mjs'); "
                 "await import('./wrangler/scripts/staging-use-pipeline.mjs');"],
                [sys.executable, "-I", "-B", "scripts/test_staging_rollback_drill.py",
                 "ClientAndControlTests.test_minimal_child_environment_runs_node_preflight_without_network",
                 "MainTests.test_success_writes_evidence_and_summary_without_secrets",
                 "MainTests.test_unproved_policy_exits_nonzero_before_any_window_or_mutation",
                 "LifecycleTests.test_failed_leg_restores_without_a_new_check_and_releases",
                 "LifecycleTests.test_ownership_authentication_failure_stops_use_and_cleanup",
                 "MainTests.test_cleanup_failure_exits_nonzero_and_still_writes_evidence",
                 "DryRunPlanPinTests.test_plan_pins_labeled_versions_and_numbered_leg_order"],
            )
            for command in commands:
                with self.subTest(executable=command[0]):
                    result = subprocess.run(command, cwd=root, env=env, capture_output=True, text=True, timeout=15)
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_staging_container_drill_shape_is_pinned(self):
        workflows = self.workflows
        self.assertEqual(staging_container_drill_errors(workflows["staging-container-drill.yml"]), [])

        def mutate(change):
            copy = deepcopy(workflows["staging-container-drill.yml"])
            change(copy)
            return staging_container_drill_errors(copy)

        def job(copy):
            return copy["jobs"]["container-drill"]

        changes = {
            "push trigger": lambda w: w["on"].update({"push": {"branches": ["main"]}}),
            "extra input": lambda w: w["on"]["workflow_dispatch"]["inputs"].update({"force": {"type": "boolean"}}),
            "pin default": lambda w: w["on"]["workflow_dispatch"]["inputs"]["backout_image"].update(
                {"default": "latest"}),
            "optional pin": lambda w: w["on"]["workflow_dispatch"]["inputs"]["backout_image"].update(
                {"required": "false"}),
            "cancelling concurrency": lambda w: w["concurrency"].update({"cancel-in-progress": "true"}),
            "own concurrency group": lambda w: w["concurrency"].update({"group": "staging-container-drill"}),
            "second job": lambda w: w["jobs"].update({"again": deepcopy(w["jobs"]["container-drill"])}),
            "production environment": lambda w: job(w).update({"environment": "production"}),
            "no environment": lambda w: job(w).pop("environment"),
            "branch condition removed": lambda w: job(w).pop("if"),
            "any branch": lambda w: job(w).update({"if": "github.ref != ''"}),
            "nonstandard runner": lambda w: job(w).update({"runs-on": "ubuntu-latest-16-cores"}),
            "job-level secret": lambda w: job(w).update({"env": {"T": "${{ secrets.CLOUDFLARE_API_TOKEN }}"}}),
            "wrangler action": lambda w: job(w)["steps"].insert(
                2, {"uses": "cloudflare/wrangler-action@pinned"}),
            "step condition": lambda w: job(w)["steps"][3].update({"if": "always()"}),
            "continue on error": lambda w: job(w)["steps"][3].update({"continue-on-error": "true"}),
            "persisted credentials": lambda w: job(w)["steps"][0]["with"].update({"persist-credentials": "true"}),
            "extra binding": lambda w: job(w)["steps"][3]["env"].update(
                {"X": "${{ secrets.TWO_BOT_STAGING_MIGRATOR_DATABASE_URL }}"}),
            "inline expression": lambda w: job(w)["steps"][3].update(
                {"run": 'python3 scripts/staging_container_drill.py --backout-image "${{ inputs.backout_image }}"'}),
            "other script": lambda w: job(w)["steps"][3].update(
                {"run": 'python3 scripts/other.py --backout-image "$BACKOUT_IMAGE"'}),
            "dropped npm ci": lambda w: job(w)["steps"].__delitem__(2),
            "lost lifecycle receipt": lambda w: job(w)["steps"][3]["env"].pop("STAGING_USE_RECEIPT"),
            "misplaced lifecycle receipt": lambda w: job(w)["steps"][3]["env"].update(
                {"STAGING_USE_RECEIPT": "unretained.ndjson"}),
            "lost drill artifact": lambda w: job(w)["steps"][4]["with"].update(
                {"path": CONTAINER_DRILL_ENV["STAGING_USE_RECEIPT"]}),
            "lost lifecycle artifact": lambda w: job(w)["steps"][4]["with"].update(
                {"path": "${{ runner.temp }}/staging-container-drill-evidence.json"}),
            "lost failure artifact": lambda w: job(w)["steps"][4].pop("if"),
            "ignored upload failure": lambda w: job(w)["steps"][4].update({"continue-on-error": "true"}),
            "empty artifact accepted": lambda w: job(w)["steps"][4]["with"].update(
                {"if-no-files-found": "ignore"}),
        }
        for label, change in changes.items():
            with self.subTest(change=label):
                self.assertTrue(mutate(change))
        # The inventory pin fails closed if the workflow disappears or gains a job.
        missing = deepcopy(workflows)
        del missing["staging-container-drill.yml"]
        self.assertTrue(workflow_policy_errors(missing))
        self.assertEqual(workflow_policy_errors(workflows), [])

    def test_staging_container_drill_sparse_checkout_materializes_runtime_inputs(self):
        workflow = self.workflows["staging-container-drill.yml"]
        checkout = workflow["jobs"]["container-drill"]["steps"][0]["with"]
        self.assertEqual(checkout["fetch-depth"], "1")
        self.assertNotIn("ref", checkout)
        self.assertNotIn("filter", checkout)
        self.assertEqual(checkout.get("sparse-checkout-cone-mode"), "false")
        self.assertTrue(checkout.get("sparse-checkout"))

        # Materialize the job's rules in a disposable checkout. The lint image's
        # Git supports sparse-checkout set but predates check-rules.
        objects, revision = subprocess.check_output(
            ["git", "rev-parse", "--path-format=absolute", "--git-path", "objects", "HEAD"],
            cwd=ROOT, text=True, timeout=10,
        ).splitlines()
        with tempfile.TemporaryDirectory() as directory:
            subprocess.run(["git", "init", "--quiet"], cwd=directory, check=True, timeout=10)
            # Borrow objects without changing Git config or the index of the runner-owned checkout.
            (Path(directory) / ".git/objects/info/alternates").write_text(objects + "\n", encoding="utf-8")
            subprocess.run(
                ["git", "sparse-checkout", "set", "--no-cone", "--stdin"], cwd=directory,
                input=checkout["sparse-checkout"], text=True, check=True, timeout=10,
            )
            subprocess.run(["git", "checkout", "--quiet", "--detach", revision], cwd=directory,
                           check=True, timeout=10)
            tracked = subprocess.check_output(["git", "ls-files", "-z"], cwd=directory, timeout=10)
            paths = tracked.rstrip(b"\0").split(b"\0")
            selected = {path for path in paths if os.path.lexists(Path(directory) / os.fsdecode(path))}

        inputs = {
            b"Dockerfile",  # The generated config still validates the other environments' images.
            b"scripts/build_identity.py",
            b"scripts/script_intake.py",
            b"scripts/staging_container_drill.py",
            b"scripts/staging_drill_use.py",
            b"scripts/staging_rollback_drill.py",
            b"scripts/staging_rollout.py",
            b"scripts/worker_container_rollback.py",
            b"wrangler/package-lock.json",
            b"wrangler/package.json",
            b"wrangler/scripts/is-direct-invocation.mjs",
            b"wrangler/scripts/ownership-control-response.mjs",
            b"wrangler/scripts/ownership-control.mjs",
            b"wrangler/scripts/staging-use-pipeline.mjs",
            b"wrangler/scripts/staging-use.mjs",
            b"wrangler/src/index.ts",
            b"wrangler/tsconfig.json",
            b"wrangler/wrangler.toml",
        }
        inputs.update(path for path in paths if path.startswith(b"wrangler/src/"))
        self.assertEqual(selected, inputs)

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

    def test_staging_privacy_verify_suite_is_required_in_worker(self):
        jobs = self.workflows["check.yml"]["jobs"]
        self.assertEqual(jobs["worker"]["if"], "${{ !cancelled() "
                         "&& (github.event_name != 'pull_request' || needs.job-inputs.outputs.pr-gate == 'success') }}")
        command = "PYTHONDONTWRITEBYTECODE=1 python3 ../scripts/test_staging_privacy_verify_read.py -v"
        steps = [step for step in jobs["worker"]["steps"] if step.get("run") == command]
        self.assertEqual(len(steps), 1, "worker must run the collector suite exactly once")
        self.assertNotIn("if", steps[0])
        self.assertNotIn("continue-on-error", steps[0])
        self.assertIn("worker", jobs["ci-ok"]["needs"])
        aggregate = next(step for step in jobs["ci-ok"]["steps"]
                         if step.get("name") == "Aggregate CI verdict")
        self.assertEqual(aggregate["env"]["WORKER_RESULT"], "${{ needs.worker.result }}")
        self.assertIn('(\"worker\", \"WORKER_RESULT\")', aggregate["run"])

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

    def test_staging_ownership_status_shape_is_pinned(self):
        workflows = self.workflows
        self.assertEqual(staging_ownership_status_errors(workflows["staging-ownership-status.yml"]), [])

        def mutate(change):
            copy = deepcopy(workflows["staging-ownership-status.yml"])
            change(copy)
            return staging_ownership_status_errors(copy)

        def job(copy):
            return copy["jobs"]["status"]

        changes = {
            "push trigger": lambda w: w["on"].update({"push": {"branches": ["main"]}}),
            "schedule trigger": lambda w: w["on"].update({"schedule": [{"cron": "0 * * * *"}]}),
            "with inputs": lambda w: w["on"].update({"workflow_dispatch": {"inputs": {"force": {"type": "boolean"}}}}),
            "top-level permissions": lambda w: w.update({"permissions": {"contents": "read"}}),
            "workflow-level secret": lambda w: w.update(
                {"env": {"T": "${{ secrets.STAGING_OWNERSHIP_CONTROL_TOKEN }}"}}),
            "cancelling concurrency": lambda w: w["concurrency"].update({"cancel-in-progress": "true"}),
            "shared concurrency group": lambda w: w["concurrency"].update({"group": "staging-lifecycle"}),
            "second job": lambda w: w["jobs"].update({"again": deepcopy(job(w))}),
            "wrong environment": lambda w: job(w).update({"environment": "staging-events-read"}),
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
                {"env": {"T": "${{ secrets.STAGING_OWNERSHIP_CONTROL_TOKEN }}"}}),
            "step condition": lambda w: job(w)["steps"][3].update({"if": "always()"}),
            "continue on error": lambda w: job(w)["steps"][3].update({"continue-on-error": "true"}),
            "extra step": lambda w: job(w)["steps"].append({"run": "echo done"}),
            "persisted credentials": lambda w: job(w)["steps"][0]["with"].update(
                {"persist-credentials": "true"}),
            "extra secret": lambda w: job(w)["steps"][3]["env"].update(
                {"X": "${{ secrets.CLOUDFLARE_API_TOKEN }}"}),
            "dropped token": lambda w: job(w)["steps"][3]["env"].pop("OWNERSHIP_CONTROL_TOKEN"),
            "dropped worker url": lambda w: job(w)["steps"][3]["env"].pop("STAGING_WORKER_URL"),
            "blanket secrets": lambda w: job(w)["steps"][3]["env"].update({"ALL": "${{ toJSON(secrets) }}"}),
            "inline expression": lambda w: job(w)["steps"][3].update(
                {"run": 'node scripts/staging-ownership-status.mjs "${{ vars.STAGING_WORKER_URL }}"'}),
            "shell trace": lambda w: job(w)["steps"][3].update(
                {"run": "set -x\nnode scripts/staging-ownership-status.mjs"}),
            "other script": lambda w: job(w)["steps"][3].update(
                {"run": "node scripts/other.mjs"}),
            "takeover step": lambda w: job(w)["steps"][3].update(
                {"run": "node scripts/ownership-control.mjs deployment-takeover"}),
            "wrangler action": lambda w: job(w)["steps"].insert(
                2, {"uses": "cloudflare/wrangler-action@pinned"}),
        }
        for label, change in changes.items():
            with self.subTest(change=label):
                self.assertTrue(mutate(change))
        # The inventory pin fails closed if the workflow disappears or gains a job.
        missing = deepcopy(workflows)
        del missing["staging-ownership-status.yml"]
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

    def test_five_minute_schedulers_fail_closed_on_missing_bindings(self):
        workflows = self.workflows
        self.assertEqual(scheduled_binding_audit_errors(workflows), [])

        def tracker_run_step(copy):
            steps = copy["slow-burn-tracker.yml"]["jobs"]["tracker"]["steps"]
            return next(step for step in steps
                        if "slow_burn_tracker.py" in step.get("run", ""))

        def tracker_env(copy):
            return tracker_run_step(copy)["env"]

        def notice_step(copy, job_id):
            steps = copy["synthetic-user-flow.yml"]["jobs"][job_id]["steps"]
            return next(step for step in steps
                        if str(step.get("name", "")).startswith("Fail closed when the "))

        def notice_run(copy, job_id, transform):
            notice_step(copy, job_id)["run"] = transform(notice_step(copy, job_id)["run"])

        mutations = {
            "slow-burn schedule coarsened": lambda w: w["slow-burn-tracker.yml"]["on"][
                "schedule"].__setitem__(0, {"cron": "*/6 * * * *"}),
            "nightly gains a five-minute schedule": lambda w: w["nightly.yml"]["on"][
                "schedule"].__setitem__(0, {"cron": "*/5 * * * *"}),
            "tracker drops the bearer handoff": lambda w: tracker_env(w).pop(
                "METRICS_SCRAPE_TOKEN"),
            "tracker drops the url handoff": lambda w: tracker_env(w).pop(
                "STAGING_WORKER_URL"),
            "tracker run step gated": lambda w: tracker_run_step(w).__setitem__(
                "if", "false"),
            "tracker run tolerates failure": lambda w: tracker_run_step(w).__setitem__(
                "continue-on-error", True),
            "tracker run step shell override": lambda w: tracker_run_step(w).__setitem__(
                "shell", "echo {0}"),
            "tracker job shell default": lambda w: w["slow-burn-tracker.yml"]["jobs"][
                "tracker"].__setitem__("defaults", {"run": {"shell": "echo {0}"}}),
            "slow-burn workflow shell default": lambda w: w["slow-burn-tracker.yml"].__setitem__(
                "defaults", {"run": {"shell": "echo {0}"}}),
            "staging notice gated off": lambda w: notice_step(w, "staging").__setitem__(
                "if", "false"),
            "staging notice tolerates failure": lambda w: notice_step(w, "staging").__setitem__(
                "continue-on-error", True),
            "staging notice neutralizes its exit": lambda w: notice_run(
                w, "staging", lambda run: run.replace("exit 1", "exit 1 || true")),
            "staging notice warns": lambda w: notice_run(
                w, "staging", lambda run: run.replace("::error::", "::warning::")),
            "staging notice loses its exit": lambda w: notice_run(
                w, "staging", lambda run: run.replace("exit 1", "exit 0")),
            "staging notice drops the binding name": lambda w: notice_run(
                w, "staging", lambda run: run.replace("STAGING_WORKER_URL", "the target var")),
            "staging notice renamed": lambda w: notice_step(w, "staging").update(
                {"name": "Note"}),
            "prod notice warns": lambda w: notice_run(
                w, "prod-passive", lambda run: run.replace("::error::", "::warning::")),
            "prod notice loses its exit": lambda w: notice_run(
                w, "prod-passive", lambda run: run.replace("exit 1", "exit 0")),
            "prod notice gated off": lambda w: notice_step(w, "prod-passive").__setitem__(
                "if", "false"),
            "prod notice tolerates failure": lambda w: notice_step(w, "prod-passive").__setitem__(
                "continue-on-error", True),
            "prod notice neutralizes its exit": lambda w: notice_run(
                w, "prod-passive", lambda run: run.replace("exit 1", "exit 1 || true")),
        }
        for label, change in mutations.items():
            with self.subTest(change=label):
                changed = deepcopy(workflows)
                change(changed)
                self.assertTrue(scheduled_binding_audit_errors(changed), label)
                self.assertTrue(workflow_policy_errors(changed), label)

    def test_gradual_promote_proof_shape_is_pinned(self):
        workflows = self.workflows
        self.assertEqual(gradual_promote_proof_errors(workflows["gradual-promote-proof.yml"]), [])

        def mutate(change):
            copy = deepcopy(workflows["gradual-promote-proof.yml"])
            change(copy)
            return gradual_promote_proof_errors(copy)

        def job(copy):
            return copy["jobs"]["proof"]

        changes = {
            "push trigger": lambda w: w["on"].update({"push": {"branches": ["main"]}}),
            "rollback-only mode": lambda w: w["on"]["workflow_dispatch"]["inputs"]["mode"].update(
                {"options": ["rollback"]}),
            "mode default rollback": lambda w: w["on"]["workflow_dispatch"]["inputs"]["mode"].update(
                {"default": "rollback"}),
            "dropped domain input": lambda w: w["on"]["workflow_dispatch"]["inputs"].pop("domain"),
            "extra input": lambda w: w["on"]["workflow_dispatch"]["inputs"].update(
                {"extra": {"type": "string", "required": "false"}}),
            "confirm default": lambda w: w["on"]["workflow_dispatch"]["inputs"]["confirm_worker"].update(
                {"default": "two-bot-next-gradual-proof"}),
            "top-level permissions": lambda w: w.update({"permissions": {"contents": "read"}}),
            "cancelling concurrency": lambda w: w["concurrency"].update({"cancel-in-progress": "true"}),
            "shared concurrency group": lambda w: w["concurrency"].update({"group": "staging-lifecycle"}),
            "second job": lambda w: w["jobs"].update({"again": deepcopy(job(w))}),
            "proof depends on another job": lambda w: job(w).update({"needs": "other"}),
            "proof runs after failure": lambda w: job(w).update({"if": "always()"}),
            "production environment": lambda w: job(w).update({"environment": "production"}),
            "no environment": lambda w: job(w).pop("environment"),
            "branch condition removed": lambda w: job(w).pop("if"),
            "write grant": lambda w: job(w).update({"permissions": {"contents": "write"}}),
            "longer timeout": lambda w: job(w).update({"timeout-minutes": "60"}),
            "nonstandard runner": lambda w: job(w).update({"runs-on": "ubuntu-latest-16-cores"}),
            "legacy routing": lambda w: job(w).update(
                {"runs-on": LEGACY_ROUTED_RUNNER.format(job="check")}),
            "repinned action": lambda w: job(w)["steps"][3].update(
                {"uses": "TogetherWeOwn/.github/actions/gradual-promote@main"}),
            "dropped error-rate threshold": lambda w: job(w)["steps"][3]["with"].pop("error-rate-threshold"),
            "widened allow-indexable": lambda w: job(w)["steps"][3]["with"].update({"allow-indexable": "true"}),
            "production secret": lambda w: job(w)["steps"][3]["with"].update(
                {"api-token": "${{ secrets.PRODUCTION_CLOUDFLARE_API_TOKEN }}"}),
            "inline expression": lambda w: job(w)["steps"][2].update(
                {"run": 'echo "${{ inputs.confirm_worker }}"'}),
            "upload may be missing": lambda w: job(w)["steps"][4]["with"].update({"if-no-files-found": "error"}),
            "upload not always": lambda w: job(w)["steps"][4].pop("if"),
            "checkout conditional": lambda w: job(w)["steps"][0].update({"if": "always()"}),
            "guard conditional": lambda w: job(w)["steps"][2].update({"if": "always()"}),
            "gradual continue-on-error": lambda w: job(w)["steps"][3].update({"continue-on-error": "true"}),
            "guard without length gate": lambda w: job(w)["steps"][2].update(
                {"run": job(w)["steps"][2]["run"].replace("${#CANDIDATE_TAG}", "CANDIDATE_TAG")}),
            "guard without single-label rejection": lambda w: job(w)["steps"][2].update(
                {"run": job(w)["steps"][2]["run"].replace("two-bot-next-gradual-proof.*.*.workers.dev",
                                                         "two-bot-next-gradual-proof-rejected")}),
        }
        for label, change in changes.items():
            with self.subTest(change=label):
                self.assertTrue(mutate(change))
        # The inventory pin fails closed if the workflow disappears or gains a job.
        missing = deepcopy(workflows)
        del missing["gradual-promote-proof.yml"]
        self.assertTrue(workflow_policy_errors(missing))
        self.assertEqual(workflow_policy_errors(workflows), [])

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

    def test_check_toolchains_match_the_repository_pin(self):
        channel = tomllib.loads((ROOT / "rust-toolchain.toml").read_text())["toolchain"]["channel"]
        self.assertRegex(channel, r"^\d+\.\d+\.\d+$")
        installers = {
            job_id: [step for step in job.get("steps", [])
                     if self.rust_installer("check.yml", step)]
            for job_id, job in self.workflows["check.yml"]["jobs"].items()
        }
        installers = {job: steps for job, steps in installers.items() if steps}
        self.assertEqual(set(installers), {
            "check", "rust-tests", "coverage-plan", "coverage-shard",
            "coverage-archive-shard",
            "ignored-db-stores", "ignored-db-runtime",
            "fuzz-compile",
        })
        for job_id, steps in installers.items():
            with self.subTest(job=job_id):
                self.assertEqual(len(steps), 1)
                if job_id == "fuzz-compile":
                    # libFuzzer needs nightly; pinned date, not floating stable.
                    self.assertEqual(steps[0]["env"]["RUST_TOOLCHAIN"], "nightly-2026-10-01")
                    self.assertEqual(set(steps[0]["env"]["RUST_COMPONENTS"].replace(" ", "").split(",")),
                                     {"rust-src"})
                    continue
                # Floating stable can install a different fmt/clippy than Cargo
                # selects from the repository pin inside the job container.
                self.assertEqual(steps[0]["env"]["RUST_TOOLCHAIN"], channel)
        self.assertEqual(set(installers["check"][0]["env"]["RUST_COMPONENTS"].replace(" ", "").split(",")),
                         {"rustfmt", "clippy"})

    def pinned_toolchain_lanes(self, channel):
        # Every PR-gating job that installs the repository pin: all of
        # check.yml (the ci-ok aggregate) and the shared nextest lane it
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

    def test_rust_toolchain_installs_are_retry_guarded(self):
        # `rustup toolchain install` inside the installer failed once on main
        # with `Network is unreachable` syncing the channel manifest, failing
        # the job before any test ran (green on re-run). The upstream
        # installer retries only checksum-rotation failures, so the installer
        # continues on error and the next step retries the same pin and fails
        # closed. The retry must request the repository pin and every
        # component the installer requests, or a green retry can mask a drift.
        # Every PR-gating lane that installs the pin must carry the guard: a
        # 4-second install failure on ignored-db-runtime reddened PR #984
        # while the identical step passed on the other lanes of the same
        # head. The lanes are enumerated from the workflows, not listed, so a
        # new lane cannot install the pin unguarded. Scheduled and manual
        # workflows (nightly, benchmark, fuzz smoke) do not gate a PR and
        # stay out of scope.
        channel = tomllib.loads((ROOT / "rust-toolchain.toml").read_text())["toolchain"]["channel"]
        targets = self.pinned_toolchain_lanes(channel)
        for workflow_name, job_id in targets:
            with self.subTest(workflow=workflow_name, job=job_id):
                steps = self.workflows[workflow_name]["jobs"][job_id]["steps"]
                installers = [index for index, step in enumerate(steps)
                              if self.rust_installer(workflow_name, step)]
                self.assertEqual(len(installers), 1)
                index = installers[0]
                installer = steps[index]
                self.assertTrue(installer.get("continue-on-error"),
                                "toolchain installer must continue so the retry step can run")
                self.assertIn("id", installer)
                retry = steps[index + 1]
                self.assertNotIn("uses", retry)
                self.assertIn("run", retry)
                # Container steps default to sh, where `set -euo pipefail`
                # aborts before any retry runs (b7753a4). The retry needs bash.
                self.assertEqual(retry.get("shell"), "bash",
                                 "toolchain retry must run under bash, not container sh")
                self.assertEqual(retry.get("if"), f"steps.{installer['id']}.outcome == 'failure'")
                self.assertNotEqual(retry.get("continue-on-error"), True,
                                    "the retry must fail the job when the toolchain stays missing")
                self.assertIn(channel, retry["run"])
                components = self.rust_installer(workflow_name, installer)["components"]
                for component in filter(None, components.replace(" ", "").split(",")):
                    with self.subTest(component=component):
                        self.assertIn(component, retry["run"])
                with self.subTest(change="retry step removed"):
                    workflows = deepcopy(self.workflows)
                    del workflows[workflow_name]["jobs"][job_id]["steps"][index + 1]
                    retry_steps = workflows[workflow_name]["jobs"][job_id]["steps"]
                    still_guarded = (
                        len(retry_steps) > index + 1
                        and "run" in retry_steps[index + 1]
                        and retry_steps[index + 1].get("if") == f"steps.{installer['id']}.outcome == 'failure'"
                    )
                    self.assertFalse(still_guarded, "removing the retry step must fail this guard")

    def test_rust_toolchain_retry_fails_closed_behaviorally(self):
        # Behavioral pin for the retry guard above: substrings alone cannot
        # pin branch selection (deleting `[ "$attempt" -lt 5 ] || exit 1`
        # keeps every substring while the step exits 0 with no toolchain
        # installed) or the exact pin (a `rustup default stable` keeps the
        # install-line substring). Run each retry step under bash with
        # function-shimmed fake `rustup`/`sleep` (a function shim, not a
        # PATH shim, so the pin also runs in harnesses that sanitize PATH
        # on exec): always-failing rustup exits 1 after exactly 5 installs
        # with no default, and rustup succeeding on attempt 2 exits 0 having
        # defaulted the exact repository pin.
        import os
        import subprocess
        import tempfile

        channel = tomllib.loads((ROOT / "rust-toolchain.toml").read_text())["toolchain"]["channel"]
        targets = self.pinned_toolchain_lanes(channel)
        fake_prelude = (
            "rustup() {\n"
            "  printf '%s\\n' \"$*\" >> \"$FAKE_RUSTUP_CALLS\"\n"
            "  FAKE_N=$((${FAKE_N:-0} + 1))\n"
            "  if [ \"$FAKE_N\" -lt \"$FAKE_SUCCEED_ON\" ]; then return 1; fi\n"
            "  return 0\n"
            "}\n"
            "sleep() { :; }\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            calls_path = tmp_path / "rustup-calls.txt"
            for workflow_name, job_id in targets:
                steps = self.workflows[workflow_name]["jobs"][job_id]["steps"]
                installers = [index for index, step in enumerate(steps)
                              if self.rust_installer(workflow_name, step)]
                self.assertEqual(len(installers), 1)
                run_text = str(steps[installers[0] + 1]["run"])
                for case_name, succeed_on, expected_status, expected_installs in (
                    ("always-fails", "99", 1, 5),
                    ("succeeds-on-2", "2", 0, 2),
                ):
                    with self.subTest(workflow=workflow_name, job=job_id, case=case_name):
                        calls_path.write_text("", encoding="utf-8")
                        run_env = dict(os.environ)
                        run_env.update(
                            {
                                "FAKE_RUSTUP_CALLS": str(calls_path),
                                "FAKE_SUCCEED_ON": succeed_on,
                            }
                        )
                        proc = subprocess.run(
                            ["bash", "-c", fake_prelude + run_text],
                            env=run_env,
                            capture_output=True,
                            text=True,
                            timeout=30,
                        )
                        self.assertEqual(
                            proc.returncode, expected_status,
                            f"unexpected retry status: {proc.stderr}",
                        )
                        calls = calls_path.read_text(encoding="utf-8").splitlines()
                        installs = [line for line in calls if line.startswith("toolchain install ")]
                        self.assertEqual(len(installs), expected_installs,
                                         f"expected {expected_installs} installs, got: {calls}")
                        for line in installs:
                            self.assertIn(channel, line,
                                          f"retry must install the exact pin, got: {line!r}")
                        defaults = [line for line in calls if line.startswith("default ")]
                        if expected_status == 0:
                            self.assertIn(f"default {channel} --force-non-host", defaults,
                                          f"retry must default the exact pin, got: {calls}")
                        else:
                            self.assertEqual(defaults, [],
                                             f"failed retry must not default anything, got: {calls}")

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

    def test_early_rust_toolchain_install_is_retry_guarded(self):
        self.early_pinned_components_retry()

    def test_early_rust_toolchain_retry_fails_closed_behaviorally(self):
        # Execute the real retry, but never rustup or sleep: only those external
        # effects are shimmed. The early install resolves rust-toolchain.toml;
        # unlike the action retries it must not issue a new `rustup default`.
        retry = self.early_pinned_components_retry()
        fake_prelude = (
            "FAKE_N=0\n"
            "rustup() {\n"
            "  printf '%s\\0' \"$@\" >> \"$FAKE_RUSTUP_CALLS\"\n"
            "  printf '\\n' >> \"$FAKE_RUSTUP_CALLS\"\n"
            "  FAKE_N=$((FAKE_N + 1))\n"
            "  [ \"$FAKE_N\" -ge \"$FAKE_SUCCEED_ON\" ]\n"
            "}\n"
            "sleep() { :; }\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            calls_path = Path(tmp) / "rustup-calls.txt"
            for case_name, succeed_on, expected_status, expected_installs in (
                ("always-fails", "99", 1, 5),
                ("succeeds-on-2", "2", 0, 2),
            ):
                with self.subTest(case=case_name):
                    calls_path.write_bytes(b"")
                    # No inherited credentials/startup hooks, real toolchain
                    # directories or PATH tools, even if a script drifts.
                    run_env = {
                        "PATH": tmp,
                        "HOME": tmp,
                        "CARGO_HOME": str(Path(tmp) / "cargo"),
                        "RUSTUP_HOME": str(Path(tmp) / "rustup"),
                        "RUSTUP_PERMIT_COPY_RENAME": retry["env"]["RUSTUP_PERMIT_COPY_RENAME"],
                        "FAKE_RUSTUP_CALLS": str(calls_path),
                        "FAKE_SUCCEED_ON": succeed_on,
                    }
                    proc = subprocess.run(
                        ["/bin/bash", "--noprofile", "--norc", "-eo", "pipefail",
                         "-c", fake_prelude + retry["run"]],
                        env=run_env, capture_output=True, text=True, timeout=5,
                    )
                    self.assertEqual(proc.returncode, expected_status,
                                     f"unexpected early retry status: {proc.stderr}")
                    self.assertEqual(
                        calls_path.read_bytes().splitlines(),
                        [b"toolchain\0install\0--no-self-update\0"] * expected_installs,
                        "early retry must install exactly the repository-selected toolchain; "
                        "no extra arguments or default command",
                    )

    def test_runner_must_be_explicit_standard_public_hosted(self):
        job_id = "capture-budget"
        self.assertTrue(runner_allowed(job_id, self.workflows["pipeline-benchmark.yml"]["jobs"][job_id]["runs-on"]))
        for runs_on in (LEGACY_ROUTED_RUNNER.format(job=job_id), IMAGE_SMOKE_RUNNER,
                        "ubuntu-latest-16-cores", ["ubuntu-latest"], ["self-hosted"],
                        "${{ vars.CI_OVERFLOW_RUNNER }}", "${{ matrix.runner }}"):
            with self.subTest(runs_on=runs_on):
                self.assertFalse(runner_allowed(job_id, runs_on))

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

    def test_rust_tests_boat_routes_by_event_and_variable(self):
        workflow = self.workflows["check.yml"]
        self.assertEqual(set(workflow["on"]), {
            "pull_request", "merge_group", "push", "schedule", "workflow_dispatch",
        })
        self.assertEqual(workflow["on"]["pull_request"], {"types": ["opened", "synchronize", "reopened", "ready_for_review"]})

        repository = "TogetherWeOwn/two-bot-next"
        defaults = {
            "github.event_name": "pull_request",
            "github.repository": repository,
            "github.event.repository.private": False,
            "github.event.pull_request.head.repo.full_name": repository,
            "github.event.pull_request.base.ref": "main",
            "github.ref": "refs/pull/2720/merge",
            "github.ref_protected": False,
            "github.run_attempt": "1",
            "github.actor": "Rick7C2",
            "github.triggering_actor": "Rick7C2",
            "vars.CI_HEAVY_RUNNER": "boat",
        }
        app = {"github.actor": "togetherweown[bot]", "github.triggering_actor": "togetherweown[bot]"}
        project_app = {"github.actor": "two-ops-two-bot-next[bot]",
                       "github.triggering_actor": "two-ops-two-bot-next[bot]"}
        push = {"github.event_name": "push", "github.ref": "refs/heads/main", "github.ref_protected": True}
        cases = (
            ("eligible maintainer", {}, "boat"),
            ("eligible app", app, "boat"),
            ("eligible project app", project_app, "boat"),
            ("protected main push", {**app, **push}, "boat"),
            ("unprotected main push", {**push, "github.ref_protected": False}, PUBLIC_RUNNER),
            ("branch push", {**push, "github.ref": "refs/heads/other"}, PUBLIC_RUNNER),
            ("fork PR", {"github.event.pull_request.head.repo.full_name": "contributor/two-bot-next"}, PUBLIC_RUNNER),
            ("missing PR head", {"github.event.pull_request.head.repo.full_name": ""}, PUBLIC_RUNNER),
            ("other base branch", {"github.event.pull_request.base.ref": "other"}, PUBLIC_RUNNER),
            ("private repository", {"github.event.repository.private": True}, PUBLIC_RUNNER),
            ("missing visibility", {"github.event.repository.private": None}, PUBLIC_RUNNER),
            ("other repository", {"github.repository": "TogetherWeOwn/other"}, PUBLIC_RUNNER),
            ("Dependabot", {"github.actor": "dependabot[bot]", "github.triggering_actor": "dependabot[bot]"}, PUBLIC_RUNNER),
            ("other originating actor", {"github.actor": "someone-else"}, PUBLIC_RUNNER),
            ("other triggering actor", {"github.triggering_actor": "someone-else"}, PUBLIC_RUNNER),
            ("missing triggering actor", {"github.triggering_actor": ""}, PUBLIC_RUNNER),
            ("eligible actors on a rerun", {"github.run_attempt": "2"}, PUBLIC_RUNNER),
            ("maintainer reruns Dependabot", {"github.run_attempt": "2", "github.actor": "dependabot[bot]"}, PUBLIC_RUNNER),
            ("off-list user reruns maintainer", {"github.run_attempt": "2", "github.triggering_actor": "someone-else"}, PUBLIC_RUNNER),
            ("missing attempt", {"github.run_attempt": ""}, PUBLIC_RUNNER),
            ("unset variable", {"vars.CI_HEAVY_RUNNER": ""}, PUBLIC_RUNNER),
            ("reserve closed", {"vars.CI_HEAVY_RUNNER": PUBLIC_RUNNER}, PUBLIC_RUNNER),
            ("approved label in uppercase", {"vars.CI_HEAVY_RUNNER": "BOAT"}, "boat"),
            ("other runner label", {"vars.CI_HEAVY_RUNNER": "blacksmith-2vcpu-ubuntu-2404"}, PUBLIC_RUNNER),
            *((event, {**push, "github.event_name": event}, "boat")
              for event in ("schedule", "workflow_dispatch")),
            *((event, {**push, "github.event_name": event}, PUBLIC_RUNNER)
              for event in ("merge_group", "pull_request_target", "")),
        )
        expression = self.workflows["check.yml"]["jobs"]["rust-tests"]["runs-on"]
        self.assertEqual(expression, RUST_TESTS_RUNNER)
        self.assert_runner_cases(expression, defaults, cases)

    def test_ignored_db_runtime_blacksmith_routes_by_event_and_variable(self):
        label = "blacksmith-2vcpu-ubuntu-2404"
        repository = "TogetherWeOwn/two-bot-next"
        defaults = {
            "github.event_name": "pull_request",
            "github.repository": repository,
            "github.event.pull_request.head.repo.full_name": repository,
            "vars.CI_BLACKSMITH_2VCPU": label,
        }
        cases = (
            ("same-repository PR without Boat", {}, PUBLIC_RUNNER),
            ("fork PR", {"github.event.pull_request.head.repo.full_name": "contributor/two-bot-next"}, PUBLIC_RUNNER),
            ("missing PR head", {"github.event.pull_request.head.repo.full_name": ""}, PUBLIC_RUNNER),
            ("unset variable", {"vars.CI_BLACKSMITH_2VCPU": ""}, PUBLIC_RUNNER),
            ("reserve closed", {"vars.CI_BLACKSMITH_2VCPU": PUBLIC_RUNNER}, PUBLIC_RUNNER),
            ("approved Blacksmith label on PR", {"vars.CI_BLACKSMITH_2VCPU": label.upper()}, PUBLIC_RUNNER),
            ("other size", {"vars.CI_BLACKSMITH_2VCPU": "blacksmith-4vcpu-ubuntu-2404"}, PUBLIC_RUNNER),
            ("other provider", {"vars.CI_BLACKSMITH_2VCPU": "boat"}, PUBLIC_RUNNER),
            *((event, {"github.event_name": event, "github.event.pull_request.head.repo.full_name": ""}, label)
              for event in ("merge_group", "push", "schedule", "workflow_dispatch")),
        )
        expression = self.workflows["check.yml"]["jobs"]["ignored-db-runtime"]["runs-on"]
        self.assertEqual(expression, expected_runner("check.yml", "ignored-db-runtime"))
        self.assert_runner_cases(expression, defaults, cases)

    def test_release_path_boat_requires_a_trusted_first_attempt_on_protected_main(self):
        defaults = {
            "github.repository": "TogetherWeOwn/two-bot-next",
            "github.event_name": "push",
            "github.event.pull_request.head.repo.full_name": "",
            "github.event.pull_request.base.ref": "",
            "github.base_ref": "",
            "vars.CI_HEAVY_RUNNER": "boat",
            "vars.CI_BLACKSMITH_2VCPU": "",
            "vars.CI_BLACKSMITH_HEAVY": "",
            "inputs.allow_blacksmith": False,
        }
        cases = (
            ("main push", {}, "boat"),
            ("main schedule", {"github.event_name": "schedule"}, "boat"),
            ("main dispatch", {"github.event_name": "workflow_dispatch"}, "boat"),
            ("unprotected main", {"github.ref_protected": False}, PUBLIC_RUNNER),
            ("dispatch off main", {"github.event_name": "workflow_dispatch",
                                   "github.ref": "refs/heads/topic"}, PUBLIC_RUNNER),
            ("queue with unknown PR origins", {"github.event_name": "merge_group"}, PUBLIC_RUNNER),
            ("fork PR", {"github.event_name": "pull_request",
                         "github.event.pull_request.head.repo.full_name": "contributor/two-bot-next"}, PUBLIC_RUNNER),
            ("PR target", {"github.event_name": "pull_request_target"}, PUBLIC_RUNNER),
            ("rerun", {"github.run_attempt": "2"}, PUBLIC_RUNNER),
            ("unknown actor", {"github.actor": "contributor"}, PUBLIC_RUNNER),
            ("unknown triggering actor", {"github.triggering_actor": "contributor"}, PUBLIC_RUNNER),
            ("private repository", {"github.event.repository.private": True}, PUBLIC_RUNNER),
            ("missing visibility", {"github.event.repository.private": None}, PUBLIC_RUNNER),
            ("another repository", {"github.repository": "TogetherWeOwn/other"}, PUBLIC_RUNNER),
            ("unset variable", {"vars.CI_HEAVY_RUNNER": ""}, PUBLIC_RUNNER),
            ("overflow off", {"vars.CI_HEAVY_RUNNER": PUBLIC_RUNNER}, PUBLIC_RUNNER),
            ("unapproved runner", {"vars.CI_HEAVY_RUNNER": "boat-large"}, PUBLIC_RUNNER),
            *((actor, {"github.actor": actor, "github.triggering_actor": actor}, "boat")
              for actor in ("togetherweown[bot]", "two-ops-two-bot-next[bot]")),
        )
        for workflow, jobs in (
            ("check.yml", CHECK_PR_GATES | {"audio-receive", "fuzz-compile", "ignored-db-runtime"}),
            ("release.yml", RELEASE_READ_JOBS),
            ("sbom.yml", {"image", "verify"}),
        ):
            for job in sorted(jobs):
                with self.subTest(workflow=workflow, job=job):
                    expression = self.workflows[workflow]["jobs"][job]["runs-on"]
                    self.assert_runner_cases(expression, defaults, cases)

    def test_blacksmith_pr_gate_routes_by_event_repository_and_variable(self):
        label = "blacksmith-2vcpu-ubuntu-2404"
        repository = "TogetherWeOwn/two-bot-next"
        defaults = {
            "github.event_name": "pull_request",
            "github.repository": repository,
            "github.event.pull_request.head.repo.full_name": repository,
            "vars.CI_BLACKSMITH_2VCPU": label,
        }
        cases = (
            ("same-repository PR", {}, label),
            ("fork PR", {"github.event.pull_request.head.repo.full_name": "fork/two-bot-next"}, PUBLIC_RUNNER),
            ("missing head repository", {"github.event.pull_request.head.repo.full_name": ""}, PUBLIC_RUNNER),
            ("missing variable", {"vars.CI_BLACKSMITH_2VCPU": ""}, PUBLIC_RUNNER),
            ("budget cutoff", {"vars.CI_BLACKSMITH_2VCPU": PUBLIC_RUNNER}, PUBLIC_RUNNER),
            ("invalid label", {"vars.CI_BLACKSMITH_2VCPU": "blacksmith-4vcpu-ubuntu-2404"}, PUBLIC_RUNNER),
            ("different provider", {"vars.CI_BLACKSMITH_2VCPU": "boat"}, PUBLIC_RUNNER),
            *((event, {"github.event_name": event}, PUBLIC_RUNNER) for event in
              ("push", "merge_group", "schedule", "workflow_dispatch", "pull_request_target")),
        )
        for workflow, jobs in (("check.yml", CHECK_PR_GATES - CHECK_HEAVY_PR_JOBS),
                               ("supply-chain.yml", SUPPLY_CHAIN_PR_GATES)):
            for job in sorted(jobs):
                with self.subTest(workflow=workflow, job=job):
                    expression = self.workflows[workflow]["jobs"][job]["runs-on"]
                    self.assertEqual(expression, expected_runner(workflow, job))
                    self.assert_runner_cases(expression, defaults, (*cases,
                        ("review", {"github.event_name": "pull_request_review"}, PUBLIC_RUNNER)))

        size_input = self.workflows["supply-chain.yml"]["jobs"]["pr-size-gate"]["with"]["runs-on"]
        self.assertEqual(size_input, PR_SIZE_GATE_RUNNER_INPUT)
        expression = size_input.removeprefix("${{ toJSON(").removesuffix(") }}")
        self.assert_runner_cases(expression, defaults, (*cases,
            ("same-repository review", {"github.event_name": "pull_request_review"}, label),
            ("fork review", {"github.event_name": "pull_request_review",
                             "github.event.pull_request.head.repo.full_name": "fork/two-bot-next"}, PUBLIC_RUNNER),
        ))
        self.assertNotIn("runs-on", self.workflows["pr-size.yml"]["jobs"]["pr-size-weekly"].get("with", {}))

    def test_heavy_pr_jobs_require_same_repo_trusted_actors_and_boat_switch(self):
        repository = "TogetherWeOwn/two-bot-next"
        defaults = {
            "github.repository": repository,
            "github.event_name": "pull_request",
            "github.event.pull_request.head.repo.full_name": repository,
            "github.event.pull_request.base.ref": "main",
            "github.ref": "refs/pull/42/merge",
            "vars.CI_HEAVY_RUNNER": "boat",
            "vars.CI_BLACKSMITH_HEAVY": "true",
            "vars.CI_BLACKSMITH_2VCPU": "blacksmith-2vcpu-ubuntu-2404",
            "inputs.allow_blacksmith": True,
        }
        cases = (
            ("trusted maintainer", {}, "boat"),
            ("trusted org App", {"github.actor": "togetherweown[bot]",
                                  "github.triggering_actor": "togetherweown[bot]"}, "boat"),
            ("trusted project App", {"github.actor": "two-ops-two-bot-next[bot]",
                                      "github.triggering_actor": "two-ops-two-bot-next[bot]"}, "boat"),
            ("untrusted actor", {"github.actor": "contributor"}, PUBLIC_RUNNER),
            ("untrusted triggering actor", {"github.triggering_actor": "contributor"}, PUBLIC_RUNNER),
            ("missing actor", {"github.actor": ""}, PUBLIC_RUNNER),
            ("fork", {"github.event.pull_request.head.repo.full_name": "fork/two-bot-next"}, PUBLIC_RUNNER),
            ("missing head repo", {"github.event.pull_request.head.repo.full_name": ""}, PUBLIC_RUNNER),
            ("stacked PR", {"github.event.pull_request.base.ref": "topic"}, PUBLIC_RUNNER),
            ("PR target", {"github.event_name": "pull_request_target"}, PUBLIC_RUNNER),
            ("rerun", {"github.run_attempt": "2"}, PUBLIC_RUNNER),
            ("private repository", {"github.event.repository.private": True}, PUBLIC_RUNNER),
            ("off switch", {"vars.CI_HEAVY_RUNNER": PUBLIC_RUNNER}, PUBLIC_RUNNER),
            ("unexpected label", {"vars.CI_HEAVY_RUNNER": "boat-large"}, PUBLIC_RUNNER),
        )
        for workflow, jobs in (
            ("check.yml", CHECK_HEAVY_PR_JOBS | {"container", "fuzz-compile", "ignored-db-runtime", "rust-tests"}),
            ("reusable-rust-nextest.yml", {"nextest"}),
            ("sbom.yml", {"image", "verify"}),
        ):
            for job in sorted(jobs):
                with self.subTest(workflow=workflow, job=job):
                    expression = self.workflows[workflow]["jobs"][job]["runs-on"]
                    self.assert_runner_cases(expression, defaults, cases)

        self.assert_runner_cases(self.workflows["sbom.yml"]["jobs"]["image"]["runs-on"], defaults, (
            ("PR caller without opt-in", {"inputs.allow_blacksmith": False}, PUBLIC_RUNNER),
        ))
        for workflow, job in (("check.yml", "container"), ("reusable-rust-nextest.yml", "nextest")):
            self.assert_runner_cases(self.workflows[workflow]["jobs"][job]["runs-on"], defaults, (
                ("main artifact or credential job", {"github.event_name": "push",
                                                     "github.ref": "refs/heads/main"}, PUBLIC_RUNNER),
            ))

    def test_pr_ci_jobs_follow_the_boat_switch(self):
        # Every job in a pull_request, merge_group or push workflow, and in the
        # local workflows they call, reads CI_HEAVY_RUNNER with the trusted
        # same-repository guard. Workflows listed here stay on GitHub-hosted
        # runners. Boat's overflow replay skips only fully switched workflows.
        github_only = {
            "supply-chain.yml": "PR lint, gitleaks and size gates stay on GitHub",
            "codeql.yml": "security scanning on push and schedule",
            "staging-migrate-reviewed.yml": "holds staging migration credentials",
            "pipeline-benchmark.yml": "timings compare a GitHub-hosted baseline",
            "pr-evidence.yml": "T0 evidence publisher; its runner changes under T0 review",
        }
        # Org reusable calls run the central workflow's own runner; the replay
        # treats them as neutral. Any new external call must be listed here.
        neutral_calls = {("review-rules.yml", "review-rules"), ("test-guard.yml", "test-guard")}
        triggers = {"pull_request", "merge_group", "push"}
        pr_ci = {name for name, workflow in self.workflows.items() if triggers & set(workflow["on"])}
        self.assertLessEqual(set(github_only), pr_ci, "remove allowlisted workflows that no longer run PR CI")
        switched = pr_ci - set(github_only)
        for name in sorted(switched):
            for job in self.workflows[name]["jobs"].values():
                target = job.get("uses", "")
                if target.startswith("./.github/workflows/"):
                    switched.add(target.removeprefix("./.github/workflows/"))
        self.assertTrue({"check.yml", "sbom.yml", "reusable-rust-nextest.yml", "mutation.yml",
                         "ci-speed.yml"} <= switched)
        repository = "TogetherWeOwn/two-bot-next"
        defaults = {
            "github.event_name": "pull_request",
            "github.event.pull_request.head.repo.full_name": repository,
            "github.event.pull_request.base.ref": "main",
            "github.base_ref": "main",
            "github.ref": "refs/pull/42/merge",
            "github.ref_protected": False,
            "vars.CI_BLACKSMITH_2VCPU": "",
            "vars.CI_BLACKSMITH_HEAVY": "",
            "inputs.allow_blacksmith": True,
        }
        main = {"github.ref": "refs/heads/main", "github.ref_protected": True,
                "github.event.pull_request.head.repo.full_name": "", "github.event.pull_request.base.ref": ""}
        off_cases = tuple(
            (f"{event} with {label or 'unset'} switch",
             {"vars.CI_HEAVY_RUNNER": label, **({} if event == "pull_request" else {**main, "github.event_name": event})},
             PUBLIC_RUNNER)
            for label in (PUBLIC_RUNNER, "") for event in
            ("pull_request", "merge_group", "push", "schedule", "workflow_dispatch"))
        on_cases = (
            ("trusted same-repository PR", {"vars.CI_HEAVY_RUNNER": "boat"}, "boat"),
            ("fork PR", {"vars.CI_HEAVY_RUNNER": "boat",
                         "github.event.pull_request.head.repo.full_name": "fork/two-bot-next"}, PUBLIC_RUNNER),
            ("untrusted actor", {"vars.CI_HEAVY_RUNNER": "boat", "github.actor": "contributor"}, PUBLIC_RUNNER),
            ("merge queue", {**main, "github.event_name": "merge_group", "vars.CI_HEAVY_RUNNER": "boat"}, PUBLIC_RUNNER),
        )
        for name in sorted(switched):
            for job_id, job in self.workflows[name]["jobs"].items():
                with self.subTest(workflow=name, job=job_id):
                    self.assertNotIn("${{", job.get("name", job_id), "required check names stay literal")
                    if "uses" in job:
                        if not job["uses"].startswith("./.github/workflows/"):
                            self.assertIn((name, job_id), neutral_calls)
                        continue
                    runs_on = job["runs-on"]
                    self.assertIsInstance(runs_on, str)
                    self.assertIn("vars.CI_HEAVY_RUNNER == 'boat'", runs_on)
                    self.assertIn("github.event.pull_request.head.repo.full_name == github.repository", runs_on)
                    self.assert_runner_cases(runs_on, defaults, off_cases + on_cases)

    def test_heavy_blacksmith_fallback_requires_main_and_budget(self):
        label = "blacksmith-2vcpu-ubuntu-2404"
        repository = "TogetherWeOwn/two-bot-next"
        defaults = {
            "github.repository": repository,
            "github.event_name": "push",
            "github.event.pull_request.head.repo.full_name": repository,
            "github.base_ref": "main",
            "github.event.pull_request.base.ref": "main",
            "github.ref": "refs/heads/main",
            "vars.CI_BLACKSMITH_HEAVY": "true",
            "vars.CI_BLACKSMITH_2VCPU": label,
            "inputs.allow_blacksmith": True,
        }
        cases = (
            ("main fallback", {}, label),
            ("same-repository PR to main", {"github.event_name": "pull_request"}, PUBLIC_RUNNER),
            ("other repository", {"github.repository": "fork/two-bot-next",
                                  "github.event.pull_request.head.repo.full_name": "fork/two-bot-next"}, PUBLIC_RUNNER),
            ("unset opt-in", {"vars.CI_BLACKSMITH_HEAVY": ""}, PUBLIC_RUNNER),
            ("disabled opt-in", {"vars.CI_BLACKSMITH_HEAVY": "false"}, PUBLIC_RUNNER),
            ("unset allocation", {"vars.CI_BLACKSMITH_2VCPU": ""}, PUBLIC_RUNNER),
            ("account cutoff", {"vars.CI_BLACKSMITH_2VCPU": PUBLIC_RUNNER}, PUBLIC_RUNNER),
            ("different size", {"vars.CI_BLACKSMITH_2VCPU": "blacksmith-4vcpu-ubuntu-2404"}, PUBLIC_RUNNER),
            ("off-main dispatch", {"github.event_name": "workflow_dispatch", "github.ref": "refs/heads/topic"}, PUBLIC_RUNNER),
            ("tag push", {"github.event_name": "push", "github.ref": "refs/tags/v1"}, PUBLIC_RUNNER),
            ("merge queue", {"github.event_name": "merge_group", "github.ref": "refs/heads/main"}, PUBLIC_RUNNER),
            ("privileged PR trigger", {"github.event_name": "pull_request_target", "github.ref": "refs/heads/main"}, PUBLIC_RUNNER),
        )
        for workflow, job in (("check.yml", "fuzz-compile"), ("sbom.yml", "image")):
            with self.subTest(workflow=workflow, job=job):
                expression = self.workflows[workflow]["jobs"][job]["runs-on"]
                self.assertEqual(expression, expected_runner(workflow, job))
                main_cases = tuple((event, {"github.event_name": event}, label)
                                   for event in ("schedule", "workflow_dispatch"))
                self.assert_runner_cases(expression, defaults, cases + main_cases)

        sbom = self.workflows["sbom.yml"]
        self.assertEqual(sbom["jobs"]["verify"]["runs-on"], sbom["jobs"]["image"]["runs-on"])
        opt_in = sbom["on"]["workflow_call"]["inputs"]["allow_blacksmith"]
        self.assertEqual(opt_in["type"], "boolean")
        self.assertEqual(opt_in["default"], "false")
        self.assertEqual(self.workflows["check.yml"]["jobs"]["supply-chain"]["with"]["allow_blacksmith"], "true")
        self.assertNotIn("allow_blacksmith", self.workflows["release.yml"]["jobs"]["release-sbom"]["with"])
        self.assert_runner_cases(sbom["jobs"]["image"]["runs-on"], defaults, (
            ("release dispatch", {"github.event_name": "workflow_dispatch", "github.ref": "refs/heads/main",
                                  "inputs.allow_blacksmith": False}, PUBLIC_RUNNER),
        ))

        benchmark = self.workflows["pipeline-benchmark.yml"]
        probe = benchmark["on"]["workflow_dispatch"]["inputs"]["blacksmith_probe"]
        self.assertEqual((probe["type"], probe["default"]), ("boolean", "false"))
        job = benchmark["jobs"]["benchmark"]
        self.assertEqual(job["runs-on"], BENCHMARK_RUNNER)
        defaults = {**defaults, "github.event_name": "workflow_dispatch",
                    "github.ref": "refs/heads/main", "inputs.blacksmith_probe": True}
        self.assert_runner_cases(job["runs-on"], defaults, (
            ("main pilot probe", {}, label),
            ("ordinary main dispatch", {"inputs.blacksmith_probe": False}, PUBLIC_RUNNER),
            ("off-main dispatch", {"github.ref": "refs/heads/topic"}, PUBLIC_RUNNER),
            ("account cutoff", {"vars.CI_BLACKSMITH_2VCPU": PUBLIC_RUNNER}, PUBLIC_RUNNER),
            ("unset opt-in", {"vars.CI_BLACKSMITH_HEAVY": ""}, PUBLIC_RUNNER),
            *((event, {"github.event_name": event}, PUBLIC_RUNNER)
              for event in ("pull_request", "schedule", "push")),
        ))
        comparison = next(step for step in job["steps"] if step.get("name") == "Compare committed baseline")
        self.assertEqual(comparison["if"],
                         "!(github.event_name == 'workflow_dispatch' && github.ref == 'refs/heads/main' "
                         "&& inputs.blacksmith_probe) "
                         "&& hashFiles('docs/pipeline-benchmark-baseline.json') != ''")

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

    def test_certify_promotion_runner_must_be_explicit_public_hosted(self):
        # Artifact-only certification retains service/container isolation and
        # the same direct hosted selector as every other ordinary job.
        canonical = PUBLIC_RUNNER
        job = self.workflows["deploy-staging.yml"]["jobs"]["certify-promotion"]
        self.assertTrue(runner_allowed("certify-promotion", canonical))
        for runs_on in (LEGACY_ROUTED_RUNNER.format(job="certify-promotion"),
                        "ubuntu-latest-16-cores", ["self-hosted"],
                        ["self-hosted", "two-selfhosted"],
                        "${{ vars.CI_OVERFLOW_RUNNER }}"):
            with self.subTest(runs_on=runs_on):
                self.assertFalse(runner_allowed("certify-promotion", runs_on))
        self.assertNotIn("services", job)
        self.assertNotIn("container", job)
        self.assertEqual(job["environment"], "staging")
        self.assertFalse(staging_qualification_assert_errors(job, "certify-promotion",
            "scripts/bot_promotion.py certify", "staging-use-certify.jsonl", "staging-use-certify"))
        self.assertNotIn("secrets", job)
        self.assertEqual(job["permissions"], {"contents": "read", "actions": "read"})
        self.assertEqual(job["runs-on"], canonical)

    def test_duplicate_keys_cannot_hide_an_enabled_job(self):
        with self.assertRaises(ValueError):
            yaml.load("jobs:\n  deploy:\n    if: '${{ false }}'\n    if: true\n", Loader=UniqueKeyLoader)

    def test_review_rules_stays_read_only_and_shadow(self):
        workflow = self.workflows["review-rules.yml"]
        self.assertEqual(set(workflow["on"]), {"pull_request", "merge_group"})
        self.assertEqual(workflow["permissions"], {})
        job = workflow["jobs"]["review-rules"]
        self.assertEqual(job["permissions"], {"contents": "read"})
        self.assertEqual(job["with"], {"packs": "rust,security,python-shell-ci", "mode": "warn"})
        self.assertNotIn("secrets", job)
        self.assertNotIn("environment", job)
        self.assertEqual(job["uses"], REUSABLE_CALLS[("review-rules.yml", "review-rules")])

    def test_public_hosted_runner_and_service_isolation(self):
        for name, workflow in self.workflows.items():
            if name == MEASUREMENT:
                self.assertTrue(is_measurement_caller(workflow, STAGING_LIFECYCLE_GROUP), name)
            for job_id, job in workflow["jobs"].items():
                with self.subTest(workflow=name, job=job_id):
                    if "uses" in job:
                        # The called workflow's own jobs are checked here too.
                        self.assertNotIn("runs-on", job)
                        self.assertEqual(job["uses"], REUSABLE_CALLS[(name, job_id)])
                        continue
                    if (name, job_id) == ("deploy-staging.yml", "certify-promotion"):
                        # Artifact-only certification still uses the direct
                        # public-hosted selector without services or a container.
                        self.assertEqual(job["runs-on"], PUBLIC_RUNNER)
                        self.assertNotIn("services", job)
                        self.assertNotIn("container", job)
                    else:
                        self.assertEqual(job["runs-on"], expected_runner(name, job_id))
                    if job.get("services"):
                        self.assertIn("container", job)
                        for service in job["services"].values():
                            self.assertNotIn("ports", service)

    def test_nextest_lane_declares_bash_and_keeps_strict_artifacts(self):
        # SDLC 2.3 CI speed pilot: the reusable lane runs in a job container
        # whose default shell is sh, so a pipefail script without an explicit
        # shell exits 2, no tests run, and the downstream parse/upload steps
        # fail on the missing files and mask the root cause. Every run step
        # declares bash, the parse names its upstream on a missing JUnit, and
        # the artifact uploads keep failing when their files are absent.
        job = self.workflows["reusable-rust-nextest.yml"]["jobs"]["nextest"]
        run_steps = [step for step in job.get("steps", []) if "run" in step]
        self.assertGreater(len(run_steps), 0)
        for step in run_steps:
            with self.subTest(step=step.get("name")):
                self.assertEqual(step.get("shell"), "bash")
        select = next(step for step in run_steps
                      if str(step.get("name", "")).startswith("Select sccache backend"))
        self.assertIn("pipefail", str(select.get("run", "")))
        run_nextest = next(step for step in run_steps
                           if str(step.get("name", "")).startswith("cargo nextest"))
        run_text = str(run_nextest.get("run", ""))
        # The JUnit path in .config/nextest.toml is profile-store relative
        # (target/nextest/ci/junit.xml), not workspace-root: the step must
        # resolve it and copy to the workspace root, keep failing when truly
        # absent, and preserve a failing nextest status with its evidence.
        self.assertIn("target/nextest/ci/junit.xml", run_text)
        self.assertIn("cp ", run_text)
        self.assertIn("test -f junit.xml", run_text)
        self.assertIn("exit $status", run_text)
        parse = next(step for step in run_steps
                     if str(step.get("name", "")).startswith("Parse JUnit"))
        self.assertIn("-f junit.xml", str(parse.get("run", "")))
        uploads = [step for step in job.get("steps", [])
                   if str(step.get("uses", "")).startswith("actions/upload-artifact@")]
        self.assertGreater(len(uploads), 0)
        for step in uploads:
            with self.subTest(upload=step.get("name")):
                self.assertEqual(step["with"]["if-no-files-found"], "error")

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

    def test_nextest_shared_backends_stay_off_pull_requests(self):
        # R2 write credentials must never reach PR- or merge-queue-built code
        # (build scripts and tests execute at a head that is not on `main`
        # yet, and a shared R2 bucket has no per-PR scope: a PR could poison
        # objects main later links). check.yml runs on merge_group, so a
        # pull_request-only denylist is not enough, and workflow_dispatch
        # accepts any branch or tag, so the event name alone is not enough
        # either. Only push and workflow_dispatch runs on `main` may use
        # shared backends; every other event or ref uses sccache on local
        # disk only. The GitHub-cache backend has the same quota shape: the
        # lane's entries share the repo Actions cache with the warm `check`
        # entry, so non-main runs must not grow it.
        lane = self.workflows["reusable-rust-nextest.yml"]["jobs"]["nextest"]
        select = next(step for step in lane.get("steps", [])
                      if str(step.get("name", "")).startswith("Select sccache backend"))
        run_text = str(select.get("run", ""))
        self.assertIn("workflow_dispatch", run_text)
        self.assertIn("github.event_name", str(select.get("env", "")))
        self.assertIn("github.ref", str(select.get("env", "")))
        self.assertIn("local disk", run_text)
        # The allowlist branch must come FIRST: a denylist (`!=`) or a
        # reordered R2 branch ahead of it would let shared-backend
        # credentials reach merge_group runs as soon as any secret is set,
        # while every substring above stays present. Nothing
        # credential-shaped may precede the guard.
        lines = run_text.splitlines()
        gate = next(i for i, line in enumerate(lines)
                    if "NEXTEST_EVENT" in line)
        # Exact pin: a denylist, dead (&& false), reordered, or ref-less
        # guard all keep the `if ` prefix, so pin the full first line.
        self.assertEqual(
            lines[gate].strip(),
            'if { [ "$NEXTEST_EVENT" = "push" ] || [ "$NEXTEST_EVENT" = "workflow_dispatch" ]; } && [ "$NEXTEST_REF" = "refs/heads/main" ]; then',
            f"push/workflow_dispatch-on-main allowlist must be the exact first branch, got: {lines[gate]!r}",
        )
        before = "\n".join(lines[:gate])
        self.assertNotIn("GITHUB_ENV", before)
        self.assertNotIn("R2_", before)
        self.assertNotIn("SCCACHE_", before)
        indent = lines[gate][: len(lines[gate]) - len(lines[gate].lstrip())]

        def outer_boundary(start, word):
            return next(
                i
                for i in range(start, len(lines))
                if lines[i].strip() == word
                and lines[i][: len(lines[i]) - len(lines[i].lstrip())] == indent
            )

        outer_else = outer_boundary(gate + 1, "else")
        outer_fi = outer_boundary(outer_else + 1, "fi")
        # The local-disk body must write nothing shared: an extra
        # SCCACHE_/R2_/GITHUB_ENV write inside it keeps every substring above
        # while leaking credentials on PR and merge-queue runs.
        disk_body = "\n".join(lines[outer_else + 1 : outer_fi])
        self.assertIn("local disk", disk_body)
        self.assertNotIn("GITHUB_ENV", disk_body)
        self.assertNotIn("R2_", disk_body)
        self.assertNotIn("SCCACHE_", disk_body)
        self.assertNotIn("AWS_", disk_body)
        # The shared backends are still configured on main: this guards
        # against gutting the step instead of guarding it.
        self.assertIn("GITHUB_ENV", "\n".join(lines[gate + 1 : outer_else]))
        # Behavioral pin: run the extracted step under bash. On
        # pull_request, merge_group, and other events the env file stays
        # empty even with all R2 vars set, and so it does on push and
        # workflow_dispatch runs at a ref other than `main` (a manual
        # dispatch can target any branch or tag); only push and
        # workflow_dispatch on `main` write the R2 lines. Catches
        # inverted/dead guards and disk-branch writes that structural pins
        # miss.
        import os
        import subprocess
        import tempfile

        r2_env = {
            "R2_BUCKET": "test-bucket",
            "R2_ENDPOINT": "https://test.example.com",
            "R2_REGION": "auto",
            "R2_KEY": "test-key",
            "R2_SECRET": "test-secret",
        }
        with tempfile.NamedTemporaryFile(mode="r", delete=False) as tmp:
            backend_env_path = tmp.name
        try:
            base = dict(os.environ)
            withheld = (
                ("pull_request", "refs/pull/1/merge"),
                ("merge_group", "refs/heads/gh-readonly-queue/main/pr-1-abc"),
                ("schedule", "refs/heads/main"),
                ("push", "refs/heads/some-feature"),
                ("workflow_dispatch", "refs/heads/some-feature"),
                ("workflow_dispatch", "refs/tags/v1.0.0"),
            )
            for event, ref in withheld:
                with self.subTest(event=event, ref=ref):
                    run_env = dict(base)
                    run_env.update(
                        {
                            "NEXTEST_EVENT": event,
                            "NEXTEST_REF": ref,
                            **r2_env,
                            "GITHUB_ENV": backend_env_path,
                        }
                    )
                    Path(backend_env_path).write_text("", encoding="utf-8")
                    proc = subprocess.run(
                        ["bash", "-c", run_text],
                        env=run_env,
                        capture_output=True,
                        text=True,
                        timeout=30,
                    )
                    self.assertEqual(proc.returncode, 0, f"{event} backend step failed: {proc.stderr}")
                    self.assertEqual(
                        Path(backend_env_path).read_text(encoding="utf-8"),
                        "",
                        f"{event} run at {ref} must not write shared-backend credentials",
                    )
            for event in ("push", "workflow_dispatch"):
                with self.subTest(event=event, ref="refs/heads/main"):
                    run_env = dict(base)
                    run_env.update(
                        {
                            "NEXTEST_EVENT": event,
                            "NEXTEST_REF": "refs/heads/main",
                            **r2_env,
                            "GITHUB_ENV": backend_env_path,
                        }
                    )
                    Path(backend_env_path).write_text("", encoding="utf-8")
                    proc = subprocess.run(
                        ["bash", "-c", run_text],
                        env=run_env,
                        capture_output=True,
                        text=True,
                        timeout=30,
                    )
                    self.assertEqual(proc.returncode, 0, f"{event} backend step failed: {proc.stderr}")
                    written = Path(backend_env_path).read_text(encoding="utf-8")
                    self.assertIn("SCCACHE_BUCKET=test-bucket", written)
                    self.assertIn("AWS_ACCESS_KEY_ID=test-key", written)
        finally:
            try:
                os.unlink(backend_env_path)
            except FileNotFoundError:
                pass
        raw = (ROOT / ".github/workflows/reusable-rust-nextest.yml").read_text(encoding="utf-8")
        self.assertNotIn("adds no cache footprint", raw)

    def test_required_nextest_withholds_r2_secrets_on_pull_request(self):
        # Even with the callee-side guard, the caller must forward R2 write
        # secrets only on push and workflow_dispatch runs on `main`.
        # check.yml runs on merge_group too, so a `!= 'pull_request'` gate
        # would forward the secrets to queued code that is not on `main`
        # yet, and workflow_dispatch accepts any branch or tag, so the event
        # name without the ref would forward them to a manual run off
        # `main`. The gate must read `ref == 'refs/heads/main' && (== 'push'
        # || == 'workflow_dispatch') && secrets.X || ''`: the seemingly
        # equivalent `== 'pull_request' && '' || secrets.X` forwards the
        # secret anyway, because '' is falsy in GitHub expressions.
        job = self.workflows["check.yml"]["jobs"]["nextest"]
        r2_keys = ("SCCACHE_BUCKET", "SCCACHE_ENDPOINT", "SCCACHE_REGION",
                   "AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY")
        for key in r2_keys:
            with self.subTest(secret=key):
                # Exact pin: the allowlist form withholds the secret on
                # pull_request, merge_group, and any ref off `main`. A
                # `!= 'pull_request'` form, an event-only form, or a leading
                # `== ... && ''` form forwards it on some dispatch while
                # keeping every substring present, so substrings cannot pin
                # this gate.
                self.assertEqual(
                    str(job["secrets"][key]),
                    "${{ github.ref == 'refs/heads/main' && (github.event_name == 'push' || github.event_name == 'workflow_dispatch') && secrets." + key + " || '' }}",
                )

    def test_required_nextest_caller_shape_is_pinned(self):
        # The promoted lane is a required check.yml job: least-privilege
        # grant, rust-selector gate like the other Rust test lanes, exact
        # tested (merge) commit into the reusable lane, and R2 secrets only off-PR
        # (pinned by the withholding test above).
        job = self.workflows["check.yml"]["jobs"]["nextest"]
        self.assertEqual(job.get("name"), "rust nextest")
        self.assertEqual(job.get("permissions"), {"contents": "read"})
        self.assertIn("job-inputs", job.get("needs", []))
        self.assertIn("needs.job-inputs.outputs.rust != 'false'", job.get("if", ""))
        self.assertEqual(job.get("uses"), "./.github/workflows/reusable-rust-nextest.yml")
        self.assertEqual(job["with"]["ref"], "${{ github.sha }}")
        self.assertNotIn("runs-on", job)
        agg = self.workflows["check.yml"]["jobs"]["ci-ok"]
        self.assertIn("nextest", agg["needs"])
        self.assertIn("NEXTEST_RESULT", "\n".join(step.get("run", "") for step in agg["steps"]))

    def test_required_nextest_timeout_ceiling_is_pinned(self):
        # Gate ceiling: the required lane must keep its 45-minute ceiling.
        # Raising it hides a wedged runner; the pin forces a reviewed change.
        job = self.workflows["reusable-rust-nextest.yml"]["jobs"]["nextest"]
        # BaseLoader keeps scalars as strings; "45" is the 45-minute ceiling.
        self.assertEqual(job.get("timeout-minutes"), "45")

    def test_nightly_sweep_runs_once_a_week(self):
        self.assertEqual(
            self.workflows["nightly.yml"]["on"]["schedule"],
            [{"cron": "17 3 * * 2"}],
        )

    def test_nightly_sweep_timeout_ceilings_are_pinned(self):
        # Schedule/dispatch get 180 minutes for the serial ignored sweep;
        # every other event keeps 45. The allow-list form fails closed, so a
        # future trigger cannot silently inherit the 180-minute ceiling. The
        # pin forces a reviewed change to either ceiling, and the trigger-set
        # pin beside it keeps the set the ceilings were chosen for explicit.
        workflow = self.workflows["nightly.yml"]
        self.assertEqual(
            set(workflow.get("on") or {}),
            {"schedule", "workflow_dispatch"},
        )
        # All four compiling jobs carry the ceiling; the `sweep` aggregate
        # is not a compiling job and is not pinned here.
        for name in ("sweep-plan", "sweep-partition", "sweep-guarded", "sweep-docs"):
            with self.subTest(job=name):
                self.assertEqual(
                    workflow["jobs"][name].get("timeout-minutes"),
                    "${{ (github.event_name == 'schedule' || github.event_name == 'workflow_dispatch') && 180 || 45 }}",
                )

    def test_pipeline_benchmark_keeps_focused_pr_coverage(self):
        workflow = self.workflows["pipeline-benchmark.yml"]
        paths = workflow["on"]["pull_request"]["paths"]
        self.assertNotIn("Cargo.lock", paths)
        self.assertIn("crates/discord/src/pipeline.rs", paths)
        self.assertIn("crates/cutover/src/gateway_funnel_commit.rs", paths)
        self.assertIn("scripts/*pipeline_bench*", paths)
        self.assertIn("workflow_dispatch", workflow["on"])
        self.assertIn("workflow_call", workflow["on"])

    def test_nextest_container_pins_disposable_database_service_address(self):
        # Same hardening as the check.yml lanes: the shared lane runs the
        # workspace lib/bins against the same disposable service, so it pins
        # the job-scoped address before the loopback forward instead of
        # depending on service-alias DNS for the whole run.
        job = self.workflows["reusable-rust-nextest.yml"]["jobs"]["nextest"]
        prerequisites = next(
            step for step in job["steps"]
            if step.get("name") == "Job-container prerequisites (loopback forward to agent-testdb)"
        )
        self.assertEqual(prerequisites.get("shell"), "bash")
        run = prerequisites["run"]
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

    def test_nextest_postgres_wal_budget_is_bounded(self):
        # Same budget as the check.yml lanes: the reusable lane shares the
        # 1 GiB tmpfs service, so it caps WAL recycling in prepare and pins
        # the cap in a verify step instead of running unbounded.
        job = self.workflows["reusable-rust-nextest.yml"]["jobs"]["nextest"]
        prepare = next(
            step for step in job["steps"]
            if step.get("name") == "Prepare isolated test databases"
        )
        verify = next(
            step for step in job["steps"]
            if step.get("name") == "Verify disposable Postgres defaults"
        )
        self.assertEqual(verify.get("shell"), "bash")
        self.assertIn("ALTER SYSTEM SET max_wal_size = '512MB'", prepare["run"])
        self.assertIn("ALTER SYSTEM SET min_wal_size = '64MB'", prepare["run"])
        self.assertIn("pg_reload_conf()", prepare["run"])
        self.assert_wal_reload_ordering_is_pinned(prepare["run"])
        self.assertIn("'max_wal_size': '512MB'", verify["run"])
        self.assertIn("'min_wal_size': '64MB'", verify["run"])

    def test_required_nextest_quarantine_ejects_without_revert(self):
        # Red-group ejection path: the `quarantine` input must exist with an
        # empty default, and the nextest step must turn each filter into a
        # `--skip` so the rest of the suite still gates. Pinned
        # cargo-nextest 0.9.99 only accepts `--skip` AFTER the `--`
        # separator, so the pin asserts the exact argv order: a `--skip`
        # before `--` fails the whole lane with a usage error.
        workflow = self.workflows["reusable-rust-nextest.yml"]
        quarantine = workflow["on"]["workflow_call"]["inputs"]["quarantine"]
        self.assertEqual(quarantine.get("default"), "")
        job = workflow["jobs"]["nextest"]
        run_nextest = next(step for step in job.get("steps", [])
                           if str(step.get("name", "")).startswith("cargo nextest"))
        self.assertEqual(run_nextest["env"]["QUARANTINE"], "${{ inputs.quarantine }}")
        run_text = str(run_nextest.get("run", ""))
        self.assertIn("--skip", run_text)
        self.assertIn("$QUARANTINE", run_text)
        self.assertIn('-- "${skip_args[@]}"', run_text)
        self.assertNotIn("--profile ci $skip_args", run_text)
        # Behavioral pin: substrings alone cannot pin branch selection (an
        # inverted empty/non-empty guard, or a flag dropped from one branch,
        # keeps every substring above while silently disabling ejection).
        # Run the extracted step under bash with a function-shimmed fake
        # `cargo` that records its argv and emits the JUnit file the rest of
        # the step copies, then pin the exact argv for both quarantine
        # states. (A function shim, not a PATH shim, so the pin also runs
        # in harnesses that sanitize PATH on exec.)
        import os
        import subprocess
        import tempfile

        base_argv = [
            "nextest", "run", "--workspace", "--lib", "--bins",
            "--features", "two-bot-core/db", "--locked", "--profile", "ci",
        ]
        cases = (
            ("empty-quarantine", "", base_argv, 0, 0),
            (
                "two-quarantine-filters",
                "red_group other_red",
                base_argv + ["--", "--skip", "red_group", "--skip", "other_red"],
                0,
                0,
            ),
            # A real nextest failure must remain the step result after the
            # JUnit report is copied for the always-run ledger/upload steps.
            ("nextest-failure", "", base_argv, 37, 37),
        )
        fake_cargo = (
            "cargo() {\n"
            "  printf '%s\\n' \"$@\" > \"$FAKE_CARGO_ARGV\"\n"
            "  mkdir -p target/nextest/ci\n"
            "  printf '<testsuites/>\\n' > target/nextest/ci/junit.xml\n"
            "  return \"${FAKE_CARGO_STATUS:-0}\"\n"
            "}\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            argv_path = tmp_path / "cargo-argv.txt"
            for case_name, quarantine_value, expected_argv, cargo_status, expected_status in cases:
                with self.subTest(case=case_name):
                    work_dir = tmp_path / ("work-" + case_name)
                    work_dir.mkdir()
                    run_env = dict(os.environ)
                    run_env.update(
                        {
                            "QUARANTINE": quarantine_value,
                            "FAKE_CARGO_ARGV": str(argv_path),
                            "FAKE_CARGO_STATUS": str(cargo_status),
                        }
                    )
                    proc = subprocess.run(
                        ["bash", "-eo", "pipefail", "-c", fake_cargo + run_text],
                        cwd=work_dir,
                        env=run_env,
                        capture_output=True,
                        text=True,
                        timeout=30,
                    )
                    self.assertEqual(
                        proc.returncode, expected_status,
                        f"unexpected step status for {case_name}: {proc.stderr}",
                    )
                    recorded = argv_path.read_text(encoding="utf-8").splitlines()
                    self.assertEqual(recorded, expected_argv)
                    report = work_dir / "junit.xml"
                    self.assertTrue(report.is_file(), f"nextest report was not copied for {case_name}")
                    self.assertEqual(report.read_text(encoding="utf-8"), "<testsuites/>\n")

    def test_ci_speed_rollout_documents_pr_local_cache(self):
        rollout = (ROOT / "docs/ci-speed-rollout.md").read_text(encoding="utf-8")
        # Markdown wraps mid-phrase, so match on whitespace-normalized text.
        flat = " ".join(rollout.split())
        self.assertIn("local disk", flat)
        self.assertNotIn("adds no cache footprint", flat)

    def test_minimal_grants_and_no_persisted_checkout_credentials(self):
        for name, workflow in self.workflows.items():
            if name == "pr-size.yml":
                self.assertEqual(workflow["permissions"], {"contents": "read"})
            else:
                self.assertEqual(workflow["permissions"], {})
            for job_id, job in workflow["jobs"].items():
                with self.subTest(workflow=name, job=job_id):
                    expected = {"contents": "read"}
                    if (name, job_id) in (("synthetic-user-flow.yml", "staging"),
                                          ("synthetic-user-flow.yml", "prod-passive")):
                        # Read workflow/job history to debounce alerts and detect
                        # recovery; open, comment on and close the incident issue.
                        expected = {"contents": "read", "actions": "read", "issues": "write"}
                    elif (name, job_id) == ("codeql.yml", "analyze"):
                        expected["security-events"] = "write"
                    elif (name, job_id) == ("supply-chain.yml", "pr-lint"):
                        expected["pull-requests"] = "read"
                    elif (name, job_id) == ("pr-evidence.yml", "pr-evidence"):
                        expected.update({"actions": "read", "pull-requests": "read"})
                    elif name == "staging-migrate-reviewed.yml" and job_id in ("authorize", "apply"):
                        expected.update({"actions": "read", "checks": "read"})
                        if job_id == "authorize":
                            expected["pull-requests"] = "read"
                    elif (name, job_id) == ("build-predecessor.yml", "build"):
                        # Verify the pinned source's Actions attempts and check runs.
                        expected.update({"actions": "read", "checks": "read"})
                    elif (name, job_id) == ("check.yml", "ci-evidence"):
                        expected["actions"] = "read"
                    elif (name, job_id) == ("test-guard.yml", "test-guard"):
                        # Marker-label actor audit via the issue-events API.
                        expected["pull-requests"] = "read"
                    elif (name, job_id) in (("staging-migrate.yml", "claim"),
                                            ("staging-migrate.yml", "apply")):
                        # Read-only fetch of the producing plan
                        # run's manifest artifact for the provenance gate.
                        expected = {"contents": "read", "actions": "read"}
                    elif (name, job_id) == ("staging-voice-move.yml", "verify-lease"):
                        # Verify the prior rehearsal run and fetch its lease artifact.
                        expected = {"contents": "read", "actions": "read"}
                    elif name == "deploy-production-recovery.yml":
                        # Recovery authenticates the committed forward receipt and its plan.
                        expected["actions"] = "read"
                    elif (name == "production-migrate.yml" and job_id in ("claim", "apply")
                          or name == "deploy-production-interrupted.yml"
                          or (name == "deploy-production.yml" and job_id.startswith("release-"))):
                        expected = {"contents": "read", "actions": "read", "checks": "read"}
                    elif (name, job_id) == ("deploy-staging.yml", "deploy"):
                        # Derives the deploy ID from today's staging
                        # Deployments, then records this one.
                        expected = {"contents": "read", "deployments": "write", "actions": "read", "checks": "read"}
                    elif (name, job_id) == ("deploy-staging.yml", "certify-promotion"):
                        # Reads the immutable artifact and asserts the live grant;
                        # only the exact readiness step holds the control credential.
                        expected = {"contents": "read", "actions": "read"}
                        self.assertEqual(job["environment"], "staging")
                        self.assertFalse(staging_qualification_assert_errors(job, job_id,
                            "scripts/bot_promotion.py certify", "staging-use-certify.jsonl", "staging-use-certify"))
                        self.assertNotIn("secrets", job)
                    elif (name, job_id) == ("deploy-production.yml", "production"):
                        # Reads immutable staging artifacts, then records this
                        # independent production Deployment event.
                        expected = {"contents": "read", "actions": "read", "checks": "read", "deployments": "write"}
                    elif (name, job_id) == ("deploy-production.yml", "guard"):
                        expected = {"contents": "read", "actions": "read", "checks": "read"}
                    elif (name, job_id) == ("production-statbot-backfill.yml", "guard"):
                        # Read the Environment and branch policies without checking out code.
                        expected = {"actions": "read"}
                    elif (name, job_id) == ("deploy-music-production.yml", "guard"):
                        # SHA on main, its check.yml verdict and the Environment protection.
                        expected = {"contents": "read", "actions": "read", "checks": "read"}
                    elif (name, job_id) == ("deploy-music-staging.yml", "qualify"):
                        # deploy-music-production's run history: production never deployed.
                        expected = {"contents": "read", "actions": "read"}
                    elif name == "deploy-music-production.yml" and job_id in ("staging", "production"):
                        # Pre-upload CI recheck; production also reads the run that uploaded staging.
                        expected = {"contents": "read", "actions": "read"}
                    elif name == "production-ownership-status.yml" or (name, job_id) in (
                        ("staging-ownership-status.yml", "inventory"),
                        ("staging-ownership-reconcile.yml", "reconcile"),
                    ):
                        expected["actions"] = "read"
                    elif (name, job_id) == ("deploy-production.yml", "recheck"):
                        # Reads workflow runs to skip while an operator
                        # dispatch is active; the compare read needs contents.
                        expected = {"contents": "read", "actions": "read"}
                    elif (name, job_id) in (("deploy-production.yml", "soak"), (STAGING_SOAK, "finish")):
                        # Reads deploy-staging runs within the bounded staging lock.
                        expected = {"contents": "read", "actions": "read"}
                    elif (name, job_id) == ("deploy-production.yml", "staging-soak-evidence"):
                        # Pure forwarding of the completed measured verdict.
                        expected = {"contents": "read"}
                    elif (name, job_id) == ("deploy-production.yml", "promotion-skipped"):
                        # No checkout or API access: only report and upload a receipt.
                        expected = {}
                    elif job_id == "rerun-refusal" and name in (
                        "voice-rest-measurement.yml", "voice-synthetic.yml"
                    ):
                        # Refuses before checkout or API access.
                        expected = {}
                    elif (name, job_id) == ("daily-digest.yml", "digest"):
                        # Cuts the vYYYY.MM.DD tag and its release, reads the
                        # production Deployments fallback, and dispatches the
                        # SBOM chain for the fresh digest tag.
                        expected = {"contents": "write", "deployments": "read",
                                    "actions": "write"}
                    elif (name, job_id) == ("staging-rollback-drill.yml", "proof"):
                        expected = {"contents": "read", "actions": "write"}
                    elif (name, job_id) == ("staging-automod-preview.yml", "dry-run"):
                        expected["id-token"] = "write"
                    elif (name, job_id) == ("daily-digest.yml", "rollback-proof-watch"):
                        # Reads the daily proof run; opens or closes its incident issue.
                        expected = {"contents": "read", "actions": "read", "issues": "write"}
                    elif (name, job_id) in (("daily-digest.yml", "alert"),
                                            ("staging-rollback-drill.yml", "alert")):
                        # Opens or comments on the check's incident issue.
                        expected = {"contents": "read", "issues": "write"}
                    elif (name, job_id) == ("release.yml", "attach-sbom"):
                        # TOG-10893: uploads verified SBOMs to the published tag.
                        expected = {"contents": "write"}
                    elif (name, job_id) == ("supply-chain.yml", "pr-size-gate"):
                        # One job updates size labels, ensures the exception
                        # label and maintains advisory and required comments.
                        expected = {"contents": "read", "issues": "write",
                                    "pull-requests": "write"}
                    elif (name, job_id) == ("pr-size.yml", "pr-size-weekly"):
                        # Advisory weekly tally: read-only count of merged PRs
                        # by size label.
                        expected = {"contents": "read", "issues": "read",
                                    "pull-requests": "read"}
                    elif (name, job_id) in (("slow-burn-tracker.yml", "tracker"),
                                            ("slow-burn-tracker.yml", "fixture")):
                        # Slow-burn card filer: files, refreshes and resolves
                        # the one tracking issue per firing key (fixture
                        # proofs under the test label).
                        expected = {"contents": "read", "issues": "write"}
                    elif (name, job_id) == ("dora-metrics.yml", "metrics"):
                        # Weekly DORA compute: reads the production
                        # Deployments history and verifies each recorded
                        # deploy's Actions run. It executes the checked-out
                        # scoring script (the dry run admits any ref), so it
                        # holds read grants only.
                        expected = {"contents": "read", "deployments": "read",
                                    "actions": "read"}
                    elif (name, job_id) == ("check.yml", "job-inputs"):
                        # Main-push tree-reuse lookup reads the merged PR and its run.
                        expected = {"contents": "read", "actions": "read", "pull-requests": "read"}
                    elif (name, job_id) == ("test-site-sweep.yml", "sweep"):
                        expected["pull-requests"] = "read"  # Check whether a site's PR is closed.
                    elif (name, job_id) == ("dora-metrics.yml", "publish"):
                        # Weekly DORA publish: commits the computed JSON and
                        # summary to the automation branch. This main-only
                        # job is the workflow's sole write grant.
                        expected = {"contents": "write"}
                    if (name, job_id) == ("help-embed-synthetic.yml", "rerun-refusal"):
                        expected = {}
                    self.assertEqual(job["permissions"], expected)
                    for step in job.get("steps", []):
                        if step.get("uses", "").startswith("actions/checkout@"):
                            self.assertEqual(step["with"]["persist-credentials"], "false")

    def test_dora_compute_is_read_only_and_publish_is_main_only(self):
        # The dry run admits any ref and executes that ref's scoring script,
        # so the compute job's token stays read-only. The write grant lives
        # in the separate publish job: it needs the compute job, runs only
        # for a live main run, and copies the two files out of the compute
        # artifact instead of executing checked-out code.
        workflow = self.workflows["dora-metrics.yml"]
        self.assertEqual(set(workflow["jobs"]), {"metrics", "publish"})
        compute = workflow["jobs"]["metrics"]
        publish = workflow["jobs"]["publish"]
        self.assertEqual(compute["permissions"],
                         {"contents": "read", "deployments": "read",
                          "actions": "read"})
        self.assertEqual(compute["if"],
                         "github.ref == 'refs/heads/main' || inputs.dry_run == true")
        self.assertEqual(compute["outputs"],
                         {"week": "${{ steps.metrics.outputs.week }}"})
        compute_runs = "\n".join(step.get("run", "") for step in compute["steps"])
        self.assertIn("scripts/dora_metrics.py", compute_runs)
        self.assertNotIn("git push", compute_runs)
        self.assertEqual(publish["permissions"], {"contents": "write"})
        self.assertEqual(publish["needs"], "metrics")
        self.assertEqual(publish["if"],
                         "inputs.dry_run != true && github.ref == 'refs/heads/main'")
        publish_runs = "\n".join(step.get("run", "") for step in publish["steps"])
        self.assertNotIn("dora_metrics.py", publish_runs)
        downloads = [step for step in publish["steps"]
                     if str(step.get("uses", "")).startswith("actions/download-artifact@")]
        self.assertEqual(len(downloads), 1)
        self.assertEqual(downloads[0]["with"]["name"],
                         "dora-metrics-${{ github.run_id }}")
        self.assertEqual(downloads[0]["with"]["path"], "ops/metrics")
        commit = next(step for step in publish["steps"]
                      if step.get("name") == "Commit the weekly DORA file")
        self.assertEqual(commit["env"]["WEEK"], "${{ needs.metrics.outputs.week }}")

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

    def test_own_trigger_workflows_serialize_at_the_top_level(self):
        # A workflow with its own triggers (anything beyond a pure
        # `workflow_call` callee) declares top-level `concurrency`, so two
        # dispatches or pushes cannot race each other on the shared runners.
        # Pure callees are serialized by their callers instead; the two
        # deploy-side workflows below serialize at the lane jobs on purpose
        # (a top-level group would queue work that must stay unqueued).
        pure_callees = {
            "deploy-production-interrupted.yml",
            "deploy-production-recovery.yml",
            "reusable-rust-nextest.yml",
            "sbom.yml",
            PRE_REAPER,  # The guarded sweep job alone acquires its dedicated queue.
        }
        exempt = {
            *pure_callees,
            # Ordinary deploys serialize at the `production` job, so an
            # automatic soak leaves the lane free for rollback. Protected
            # dispatches serialize at the workflow level.
            "deploy-production.yml",
            # Read-only staging observation and production alerting each use
            # an independent queue, never the lifecycle holders' pending slot.
            "synthetic-user-flow.yml",
        }
        for name, workflow in self.workflows.items():
            on = workflow.get("on") or {}
            triggers = {on} if isinstance(on, str) else set(on)
            if name in pure_callees:
                # Gaining an own trigger forces a concurrency decision here.
                self.assertEqual(triggers, {"workflow_call"}, name)
            if name == "deploy-production.yml":
                self.assertEqual(
                    workflow["jobs"]["production"].get("concurrency", {}).get("group"),
                    PRODUCTION_GROUP, f"{name}:production")
            if name == "synthetic-user-flow.yml":
                self.assertNotIn("concurrency", workflow)
                for job_id, group in (("staging", "synthetic-user-flow-staging"),
                                      ("prod-passive", "synthetic-user-flow-production")):
                    self.assertEqual(workflow["jobs"][job_id].get("concurrency"),
                                     {"group": group, "cancel-in-progress": "false"})
            if name in exempt:
                continue
            with self.subTest(workflow=name):
                concurrency = workflow.get("concurrency")
                self.assertIsInstance(concurrency, dict)
                group = concurrency.get("group")
                self.assertIsNotNone(group)
                self.assertTrue(str(group).strip())


if __name__ == "__main__":
    unittest.main()
