#!/usr/bin/env python3
"""Dependency-aware selector for the check.yml test jobs (TOG-12057).

Generalizes the merged TOG-12056 container-inputs pattern to the whole
matrix: PRs that touch only worker UI or unrelated docs skip the ~30-minute
Rust jobs, and affected-only runs for Rust source diffs can use a focused
Worker drift test. Fail-closed end to end:
any unrecognized path selects every job, so release-candidate and staging
validation (push to main always selects everything) never lose coverage.

Job map (each a pure function of the changed paths):
- ``rust``: the ``check`` aggregator's cargo suite plus the coverage and
  ``community-db`` jobs.
- ``worker``: the ``worker check`` job (npm typecheck/tests plus the offline
  script verifications it runs).
- ``worker-drift-only``: on an affected-only run, use the standalone
  environment drift test in place of the npm steps. Other Worker checks
  still follow ``worker``.
- ``parity``: the ``parity-docs`` job (baseline ancestry + link guard).
- ``supply``: the ``supply-chain`` SBOM/vulnerability scan. Runs when Rust
  code, dependency manifests, the runtime image inputs, ``.github/**`` or
  the selectors themselves change -- plus every push to main and the weekly
  schedule (fail-closed non-PR default). Docs-only and worker-UI-only PRs
  skip it (CI standard TOG-14877, adopted TOG-14881).
  Drafts can also defer the scan for verified offline soak tooling edits.
- ``docs``: informational only, no job gates on it. True when any changed
  path is documentation (``docs/`` or a ``*.md`` outside ``.github/``), so
  the ``docs-only PR skips heavy jobs`` verification has an explicit signal
  alongside ``rust=false``, ``supply=false`` and container ``build=false``.
- ``db-compat`` and ``migrations`` select the prior-revision database proof
  and the migration lint preflight.
- ``workflow-fixtures`` keeps the full workflow regression module for code,
  ambiguous changes and the operations guide that module reads.
- ``nextest`` runs the weekly ``rust nextest`` lane on a PR that changes its
  own inputs (the nextest profile, the reusable lane or the flake-ledger
  parser). It never follows the full plan: other changes leave it to the
  weekly run, because the coverage sweep already runs the same tests.
- ``fuzz`` selects the fuzz workspace and its local inputs. The workflow
  applies this affected-only decision to drafts; ready PRs run the lane.

Coupling notes (verified 2026-10-02, enforced by test_job_inputs.py):
- Rust tests read a pinned doc set by content (parity/cutover/commands/
  configuration/voice-rooms plus the soak/parity JSON, plus
  privacy/database-roles/rollback-delta/backup by the voice owner-grant
  journal regression, plus community-jobs/README by the exclusion
  live-keys acceptance): those docs select
  ``rust``. The soak checklist regression also reads staging-soak by content.
  preflight/runbook are existence-only inputs to the preconditions binary
  (is_file, never content), so they fall through to the worker rule below; any
  deletion forces all jobs via the deletion rule. Every other doc has no
  file reader in PR-run code, so docs-only PRs skip the Rust matrix -- but
  ANY docs/ change still selects ``worker`` because
  wrangler/test/runbook.test.ts asserts on the docs/ directory listing
  itself.
- The Worker drift test (wrangler/test/container-env-drift.test.ts) reads
  every ``TWO_*`` name in crates/ and src/, so changes there select ``worker``.
  Rust sources read by other Worker tests also need the full npm suite.
- The corpus test (crates/core/tests/voice_template_corpus.rs) includes
  tests/voice_templates/corpus.json, and validate.py pins docs/voice-rooms.md:
  both select ``rust``. Coverage and validator assets under
  tests/voice_templates/ (coverage.json, test_validator.py, README.md) are
  validated by the check job's hermetic offline step, which always runs, so
  an asset-only change there selects no job and skips the heavy matrix.
- Shared scripts, workflow and action sources, and dependency files select
  every applicable suite.
- No workflow-level ``paths:`` filter: that would skip the whole workflow
  including the always-reporting ``check`` aggregator. Selection is per-job
  via the ``job-inputs`` job's outputs.
"""

import argparse
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

# Bounded-subprocess policy (docs/bounded-subprocess-checks.md): every child
# wait is finite so a stalled child fails closed here instead of hanging
# until the external CI ceiling. Local Git diffs answer in well under a
# second; 30s bounds the stall without touching valid runs.
GIT_TIMEOUT_SECONDS = 30


class JobInputsError(RuntimeError):
    """A change diff timed out or never spawned; jobs cannot skip."""


RUST = "rust"
WORKER = "worker"
PARITY = "parity"
SUPPLY = "supply"
DOCS = "docs"
# Live voice synthetic offline suite (not a CI job; never part of ALL_JOBS).
VOICE = "voice"
DB_COMPAT = "db-compat"
MIGRATIONS = "migrations"
WORKFLOW_FIXTURES = "workflow-fixtures"
NEXTEST = "nextest"
FUZZ = "fuzz"
WORKER_DRIFT_ONLY = "worker-drift-only"
OUTPUTS = (RUST, WORKER, PARITY, SUPPLY, DOCS, VOICE, DB_COMPAT, MIGRATIONS, WORKFLOW_FIXTURES,
           NEXTEST, WORKER_DRIFT_ONLY, FUZZ)
ALL_JOBS = frozenset({RUST, WORKER, PARITY, SUPPLY})
NO_JOBS = frozenset()
SHA = re.compile(r"[0-9a-f]{40}")

# Exact files that revalidate everything (gate wiring, manifests).
ALL_EXACT = frozenset({
    ".github/workflows/check.yml",
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "deny.toml",
    "migrations.lock",
})

DEPENDENCY_FILES = frozenset({
    "Cargo.toml", "Cargo.lock", "package.json", "package-lock.json",
    "npm-shrinkwrap.json", "pnpm-lock.yaml", "yarn.lock", ".npmrc",
    "rust-toolchain", "rust-toolchain.toml", "pyproject.toml", "uv.lock",
})

# The change-detection filter itself (CI standard rule 4, TOG-14881): an edit
# to either selector or its regression suite revalidates everything rather
# than risk a silently stale gate.
SELECTOR_EXACT = frozenset({
    "scripts/job-inputs.py",
    "scripts/container-inputs.py",
    "scripts/test_job_inputs.py",
    "scripts/test_container_inputs.py",
})

# Rust sources and their fixtures: the worker drift test
# (wrangler/test/container-env-drift.test.ts) reads every TWO_* name in crates/
# AND src/, so Rust changes select the worker job too. The legacy-registry
# fixture is read by the parity job as well.
RUST_PREFIXES = (
    "sql/",
)
RUST_WORKER_PREFIXES = (
    "crates/",
    "src/",
)
# Other Worker assertions read these Rust files directly. The alert job
# catalog also reads constants from every immediate child of crates/core/src.
WORKER_RUST_INPUTS = frozenset({
    "crates/bot/src/automod_gateway.rs",
    "crates/bot/src/backup_cli.rs",
    "crates/bot/src/command_runtime.rs",
    "crates/bot/src/community_jobs.rs",
    "crates/bot/src/community_scorecard_retry.rs",
    "crates/bot/src/feed_jobs.rs",
    "crates/bot/src/gateway.rs",
    "crates/bot/src/gateway_failure.rs",
    "crates/bot/src/jobs.rs",
    "crates/bot/src/lfg_jobs.rs",
    "crates/bot/src/main.rs",
    "crates/bot/src/member_runtime.rs",
    "crates/bot/src/restore_drill.rs",
    "crates/bot/src/self_role_handlers.rs",
    "crates/bot/src/server.rs",
    "crates/bot/src/shutdown.rs",
    "crates/bot/src/voice_snapshot.rs",
    "crates/bot/src/website_jobs.rs",
    "crates/core/src/backup/dump_file.rs",
    "crates/core/src/send_admission/postgres.rs",
    "crates/discord/src/ratelimit_guard.rs",
})
TESTS_PREFIX = "tests/"

# Voice-template fixtures: only the corpus is compiled into Rust tests via
# include_str! (voice_template_corpus.rs, voice_conditions.rs,
# voice_conditions_golden.rs). The validator pins docs/voice-rooms.md and
# runs hermetically in the check job's always-on offline step, so validator
# and coverage assets need no heavy job.
VOICE_TEMPLATES_PREFIX = "tests/voice_templates/"
VOICE_TEMPLATE_RUST_INPUTS = frozenset({
    "tests/voice_templates/corpus.json",
    "tests/voice_templates/validate.py",
})

# Shared scripts can change the implementation of any gate.
SCRIPTS_PREFIX = "scripts/"

# The whole worker tree selects the worker job (typecheck, tests, and the
# env-bindings scripts under wrangler/scripts/).
WORKER_PREFIX = "wrangler/"

# Docs whose CONTENT is read in PR-run code (proven by test_job_inputs.py's
# reader-coverage test): parity/cutover by the preconditions binary,
# commands/configuration by the reference_docs test, voice-rooms by the
# fixture validator, staging-e2e-command-matrix by the matrix coverage test,
# soak/parity by the checklist and baseline guards, smoke-run-record and
# smoke-expected-responses by the smoke surface inventory link test (and
# smoke-surface-inventory for the same family of smoke content reads),
# privacy/database-roles/rollback-delta/backup by the voice owner-grant
# journal documentation regression
# (crates/core/tests/voice_owner_grants_docs.rs), tickets by the ticket
# component admission acceptance suite (include_str! in
# crates/bot/src/ticket_component_admission_acceptance_tests.rs),
# community-jobs by the exclusion live-keys acceptance (offline verification
# commands in crates/core/tests/community_exclusion_live_keys_acceptance.rs;
# its README index control lives in RUST_WORKER_DOCS below), custom-commands
# by the custom command lookup outage acceptance
# (crates/discord/tests/custom_command_lookup_outage_acceptance.rs), and
# cutover-migration-ledger by the admin token registry acceptance
# (crates/core/tests/admin_token_registry_acceptance.rs), and staging-soak
# by the planned-outage classification regression in test_soak_checklist.py.
# parity.md and the baseline also gate parity-docs. Existence-only docs
# (preflight: the preconditions binary checks is_file,
# never content) and runbook/container-readiness (worker tests only) fall
# through to the worker-only docs rule below; their absence is covered by
# the deletion rule in selection().
RUST_DOCS = frozenset({
    "docs/parity.md",
    "docs/cutover.md",
    "docs/commands.md",
    "docs/generated/commands.md",
    "docs/configuration.md",
    "docs/voice-rooms.md",
    "docs/voice-conditions-core.md",
    "docs/soak-checklist.json",
    "docs/soak-checklist.md",
    "docs/staging-soak.md",
    "docs/staging-e2e-command-matrix.md",
    "docs/smoke-expected-responses.md",
    "docs/smoke-run-record.md",
    "docs/smoke-surface-inventory.md",
    "docs/privacy.md",
    "docs/database-roles.md",
    "docs/rollback-delta.md",
    "docs/backup.md",
    "docs/tickets.md",
    "docs/community-jobs.md",
    "docs/custom-commands.md",
    "docs/cutover-migration-ledger.md",
})
PARITY_DOCS = frozenset({
    "docs/parity.md",
    "docs/parity-baseline.json",
})
# Docs read by both Rust and worker code: docs/metrics.md is pinned by Rust
# and worker tests, startup-diagnostics.md is embedded by the Rust gateway
# failure test and read by the worker docs listing assertion, and README.md
# is pinned by the exclusion live-keys index-discoverability control
# (crates/core/tests/community_exclusion_live_keys_acceptance.rs) while the
# worker docs listing assertion owns its directory shape, and
# observability-event-catalog.md is read by the Rust observability
# conformance and voice boot settings tests and by alert-rules.test.ts.
# Edits select both.
RUST_WORKER_DOCS = frozenset({
    "docs/metrics.md",
    "docs/observability-event-catalog.md",
    "docs/startup-diagnostics.md",
    "docs/README.md",
})
WORKER_DOCS = frozenset({
    "docs/internal-actions-receiver.md",  # receiver-docs.test.ts observes the shipped contract
    "docs/runbook.md",
    "docs/container-readiness.md",
})
DOCS_PREFIX = "docs/"

# Exact workflow files whose offline verifications run in the worker job
# (kept as documentation of that coupling; classification of any
# ``.github/workflows/`` edit is ALL_JOBS per CI standard rule 4, TOG-14881).
WORKER_WORKFLOWS = frozenset({
    ".github/workflows/supply-chain.yml",
    ".github/workflows/release.yml",
    ".github/workflows/daily-digest.yml",
    ".github/workflows/deploy-production.yml",
    ".github/workflows/deploy-staging.yml",
})
WORKFLOWS_PREFIX = ".github/workflows/"

# Inputs only the `rust nextest` lane reads. A deleted or mode-changed copy
# still selects the lane, so the check uses the raw changed and uncertain names.
NEXTEST_INPUTS = frozenset({
    ".config/nextest.toml",
    ".github/workflows/reusable-rust-nextest.yml",
    "scripts/ci/flake_ledger.py",
})

# fuzz/Cargo.toml starts a separate workspace, but its local dependencies
# inherit the root manifest and embed files from sql/. Exclude only the
# known unrelated crate trees; the offline fixture checks fuzz/Cargo.lock
# so a new local dependency cannot silently invalidate these exclusions.
FUZZ_UNRELATED_CRATES = frozenset({
    "music-audio", "music-nntune", "music-worker", "music-worker-dave",
    "testsupport", "voice-probe",
})
FUZZ_UNRELATED_PREFIXES = (
    "docs/", "scripts/", "tests/voice_templates/", "wrangler/",
    *(f"crates/{crate}/" for crate in sorted(FUZZ_UNRELATED_CRATES)),
)

# Repo chrome no test suite reads. Source policy such as the Gitleaks
# configuration and Dependabot settings uses the full default.
SKIP_EXACT = frozenset({
    "LICENSE",
    "CHANGELOG.md",
    ".editorconfig",
    ".gitignore",
    ".github/pull_request_template.md",
    ".github/CODEOWNERS",
})

# The worker job's release-lifecycle verification reads the release-please
# config and the copyable testsupport dependency example in CONTRIBUTING.md.
WORKER_EXACT = frozenset({
    "release-please-config.json",
    ".release-please-manifest.json",
    "CONTRIBUTING.md",
})
# The Rust shutdown test embeds the live Wrangler config, and the voice
# assistant credential test reads the container env forwarding list; their
# edits also run the worker job that owns those files.
RUST_WORKER_EXACT = frozenset({
    "wrangler/wrangler.toml",
    "wrangler/src/container-env.ts",
})

# Image-only inputs: the container selector owns the image build, and the
# check job's offline manifest step still runs ungated -- but the SBOM /
# vulnerability scan inventories exactly these files, so they select
# ``supply`` (CI standard rule 6, TOG-14881). They select no test job.
IMAGE_ONLY_EXACT = frozenset({
    "Dockerfile",
    ".dockerignore",
})

# Both Dockerfiles use COPY . . from the repository root. These offline
# report inputs are excluded by .dockerignore and have no readers in sbom.yml
# (lockfile, Trivy config/installer, native component metadata and verifiers).
# Keep these lists in the same order as the final .dockerignore rules.
SBOM_OFFLINE_PATHS = (
    "scripts/soak_evidence.py",
    "scripts/test_soak_evidence.py",
    "scripts/test_soak_evidence_fields_acceptance.py",
    "scripts/test_soak_evidence_intake_acceptance.py",
    "scripts/fixtures/soak_evidence_sample.jsonl",
    "scripts/fixtures/soak_evidence_sample.summary.json",
)
SBOM_TEST_TREES = ("crates/bot/tests", "crates/core/tests", "crates/discord/tests", "crates/store/tests")
SBOM_TEST_PATH = re.compile(r"(?:" + "|".join(SBOM_TEST_TREES) + r")/[A-Za-z0-9_][A-Za-z0-9_-]*\.rs")
COMMAND_REFERENCE_SOURCE = "crates/core/tests/reference_docs.rs"
SBOM_TEST_IGNORE_RULES = tuple(f"{tree}/*.rs" for tree in SBOM_TEST_TREES) + (f"!{COMMAND_REFERENCE_SOURCE}",)
# Audited scan boundary: the reusable job reads Cargo.lock in isolation,
# scans the two Docker images, and reads the native Dockerfile for metadata.
# Re-audit that boundary before updating the blob for scanner changes. The
# Boat-only PyYAML install step does not touch the scan inputs.
SBOM_WORKFLOW_BLOB = "8e71ea2a69da115c7fbf61e85e593d74836a9aab"

# deploy/ is image-safe but its readers are unverified: fail closed.
FAIL_CLOSED_PREFIXES = (
    "deploy/",
)


def normalize(path):
    """Repo-relative path with ./ and leading / stripped (see container-inputs)."""
    path = path.strip()
    while path.startswith("./"):
        path = path[2:]
    return path.lstrip("/")


def is_docs(path):
    """True for documentation paths (informational ``docs`` output only)."""
    path = normalize(path)
    if path.startswith(DOCS_PREFIX):
        return True
    return Path(path).suffix.lower() == ".md" and not path.startswith(".github/")


def classify(path):
    """Jobs affected by one repo-relative path (fail-closed: unknown runs all).

    The ``supply`` area rides along with ``rust`` (Rust code changes alter
    the shipped binary the scan inventories) and is additionally selected by
    the image-only inputs; ``docs`` is computed in :func:`selection`, never
    here, so every set below stays within ``ALL_JOBS``.
    """
    path = normalize(path)
    if (path in ALL_EXACT or path in SELECTOR_EXACT
            or Path(path).name in DEPENDENCY_FILES or path.endswith(".lock")
            or path.startswith((".github/actions/", ".github/scripts/", "ci/", ".cargo/", SCRIPTS_PREFIX))):
        return ALL_JOBS
    if path in IMAGE_ONLY_EXACT:
        return frozenset({SUPPLY})
    if path.startswith(RUST_WORKER_PREFIXES):
        jobs = {RUST, WORKER}
        if path == "crates/core/tests/fixtures/legacy_registry.json":
            jobs.add(PARITY)
        return frozenset(jobs)
    if path.startswith(VOICE_TEMPLATES_PREFIX):
        # Asset-only fast pass: coverage/test/readme assets are validated by
        # the check job's hermetic offline step, which always runs. Only the
        # corpus (include_str! in Rust tests) and the validator itself can
        # break the Rust matrix.
        if path in VOICE_TEMPLATE_RUST_INPUTS:
            return frozenset({RUST})
        return NO_JOBS
    if path.startswith(RUST_PREFIXES) or path.startswith(TESTS_PREFIX):
        return frozenset({RUST})
    if path in RUST_WORKER_DOCS or path in RUST_WORKER_EXACT:
        return frozenset({RUST, WORKER})
    if path.startswith(WORKER_PREFIX):
        return frozenset({WORKER})
    if path in RUST_DOCS:
        jobs = {RUST}
        if path in PARITY_DOCS:
            jobs.add(PARITY)
        return frozenset(jobs)
    if path in PARITY_DOCS or path in WORKER_DOCS:
        jobs = set()
        if path in PARITY_DOCS:
            jobs.add(PARITY)
        if path in WORKER_DOCS:
            jobs.add(WORKER)
        return frozenset(jobs)
    if path.startswith(DOCS_PREFIX) and Path(path).suffix.lower() == ".md":
        # No file reader in PR-run code (proven by the reader-coverage
        # test), but runbook.test.ts asserts on the docs/ listing itself.
        return frozenset({WORKER})
    if path.startswith(WORKFLOWS_PREFIX):
        # CI standard rule 4 (TOG-14881): `.github/**` edits revalidate
        # everything -- they change what every other gate means.
        return ALL_JOBS
    if path in SKIP_EXACT:
        return NO_JOBS
    if path in WORKER_EXACT:
        return frozenset({WORKER})
    if path.startswith(FAIL_CLOSED_PREFIXES):
        return ALL_JOBS
    # Other markdown outside docs//.github/ has no content reader.
    if Path(path).suffix.lower() == ".md" and not path.startswith(".github/"):
        return NO_JOBS
    # Fail-closed: unrecognized paths (e.g. a brand-new top-level directory)
    # run everything rather than risk silently skipped coverage.
    return ALL_JOBS


# Paths whose change can alter temp-voice behaviour or the voice synthetic
# itself (owner policy 2026-10-11: the synthetic runs on PRs only when these
# change; always after deploy-staging and every 6 h).
# crates/discord + crates/cutover use narrow voice_rooms prefixes (not broad
# voice): voice_rooms.rs is the Discord-write adapter / room persistence that
# the synthetic lifecycle exercises, plus its http test and future splits;
# sibling voice_config_*/voice_ghosts/voice_reconcile are read-only or
# config-only and never change live rooms.
VOICE_PREFIXES = (
    "crates/bot/src/voice",
    "crates/core/src/voice",
    "crates/bot/src/gateway",
    "crates/bot/src/presence",
    "crates/discord/src/voice_rooms",
    "crates/cutover/src/voice_rooms",
    "tests/voice_templates/",
)
VOICE_EXACT = frozenset({
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    ".github/workflows/check.yml",
    ".github/workflows/deploy-staging.yml",
    ".github/workflows/voice-synthetic.yml",
    "scripts/job-inputs.py",
    "scripts/staging_voice_smoke.py",
    "scripts/staging_voice_synthetic.py",
    "scripts/test_staging_voice_synthetic.py",
    "scripts/test_staging_voice_synthetic_dry_run_acceptance.py",
    "scripts/test_staging_voice_synthetic_gateway_intake_acceptance.py",
    "scripts/test_staging_voice_synthetic_owned_room_acceptance.py",
    "wrangler/src/container-env.ts",
})


def voice_selected(changed, deleted=()):
    """True when a change can affect temp-voice behaviour (fail-closed on deletions)."""
    if any(path.strip() for path in deleted):
        return True
    for path in changed:
        path = normalize(path)
        if path in VOICE_EXACT or path.startswith(VOICE_PREFIXES):
            return True
    return False


def db_compat_selected(paths):
    """Select schema inputs and changes to the compatibility proof itself."""
    for path in paths:
        parts = Path(path).parts
        if (path.startswith(("sql/", "scripts/ci/db_compatibility", "scripts/ci/fixtures/db_compatibility_"))
                or {"migrations", "sql"}.intersection(parts[:-1])
                or path in {"migrations.lock", ".github/workflows/check.yml",
                            "scripts/job-inputs.py", "crates/core/src/database_roles.rs",
                            "crates/core/src/database_tls.rs", "crates/core/src/database_url.rs",
                            "crates/core/src/scheduled_store.rs", "crates/core/src/website_store.rs",
                            "crates/cutover/src/raid_tools.rs",
                            "crates/cutover/src/db.rs", "crates/cutover/src/staging_migrate.rs",
                            "crates/store/src/migrations.rs", "crates/store/src/pool.rs",
                            "crates/bot/src/database_roles_cli.rs", "crates/store/src/web.rs"}):
            return True
    return False


def fuzz_selected(changed, uncertain):
    """Keep the complete lane unless the diff has only known unrelated paths."""
    if uncertain or not changed:
        return True
    for path in changed:
        parts = Path(path).parts
        if (parts[-1] in {"Cargo.toml", "Cargo.lock", "rust-toolchain", "rust-toolchain.toml"}
                or ".cargo" in parts or path in SELECTOR_EXACT):
            return True
        if (path not in SKIP_EXACT and path != "fuzz/README.md"
                and not path.startswith(FUZZ_UNRELATED_PREFIXES)):
            return True
    return False


def selection(changed, deleted=()):
    """Map of job -> bool for changed repo-relative paths.

    ``deleted`` paths force every job: existence gates (the preconditions
    REQUIRED_DOCS list, the worker docs/-listing assertion) cannot tell a
    modification from a deletion, so any deletion revalidates everything.

    ``supply`` additionally follows ``rust``: Rust code changes alter the
    shipped binary the SBOM/vulnerability scan inventories (CI standard
    rule 6). ``docs`` is informational only and never gates a job.
    """
    jobs = {job: False for job in (RUST, WORKER, PARITY, SUPPLY, DOCS)}
    if any(path.strip() for path in deleted):
        return {job: True for job in jobs}
    for path in changed:
        for job in classify(path):
            jobs[job] = True
    jobs[SUPPLY] = jobs[SUPPLY] or jobs[RUST]
    jobs[DOCS] = any(is_docs(path) for path in changed)
    return jobs


def git(root, *args, binary=False):
    try:
        output = subprocess.run(
            ["git", "-C", str(root), *args], capture_output=True, text=not binary, check=True,
            encoding=None if binary else "utf-8",
            errors=None if binary else "surrogateescape",
            timeout=GIT_TIMEOUT_SECONDS)
    except subprocess.TimeoutExpired as error:
        raise JobInputsError(
            f"job-inputs: git diff timeout after {GIT_TIMEOUT_SECONDS}s; "
            "next: re-run the selector; if the stall repeats, inspect the "
            "git invocation and runner state") from error
    except OSError as error:
        raise JobInputsError(
            f"job-inputs: git diff spawn failed ({error}); "
            "next: re-run the selector on a runner with git "
            "installed") from error
    return output.stdout


def git_changes(base_ref, head_ref, root=ROOT):
    """Return regular files and changes requiring all lanes, from one Git diff."""
    diff = git(root, "diff", "--raw", "--no-abbrev", "-z", "--no-renames",
               "--ignore-submodules=none", "--no-ext-diff", "--no-textconv",
               f"{base_ref}..{head_ref}", "--")
    rows = diff.split("\0")
    if rows[-1] or len(rows) % 2 == 0:
        raise JobInputsError("job-inputs: incomplete raw diff; next: verify checkout history")
    changed, uncertain = [], []
    for header, path in zip(rows[0:-1:2], rows[1:-1:2]):
        fields = header.split()
        if len(fields) != 5 or not path or not fields[0].startswith(":"):
            raise JobInputsError("job-inputs: invalid raw diff; next: verify checkout history")
        modes, status = (fields[0][1:], fields[1]), fields[-1]
        if (status == "M" and modes == ("100644", "100644")
                or status == "A" and modes == ("000000", "100644")):
            # Whitespace and unusual spellings must not alias a safe path.
            if path == normalize(path) and path.isascii() and path.isprintable():
                changed.append(path)
                continue
        uncertain.append(path)
    return changed, uncertain


def changed_files(base_ref, head_ref, root=ROOT):
    """Return all changed names for the advisory mutation planner."""
    changed, uncertain = git_changes(base_ref, head_ref, root)
    return changed + uncertain


def pr_comparison(root, base, head, merge):
    """Bind selection to the actual tested tree and include changes on both sides."""
    if not all(SHA.fullmatch(sha) for sha in (base, head, merge)):
        raise JobInputsError("job-inputs: missing event SHAs; next: verify PR event metadata")
    if git(root, "rev-list", "--parents", "-n", "1", "HEAD", "--").split() != [merge, base, head]:
        raise JobInputsError("job-inputs: checkout does not match the event merge; next: verify PR checkout")
    prior = git(root, "merge-base", "--all", base, head).strip()
    if not SHA.fullmatch(prior):
        raise JobInputsError("job-inputs: no unique merge base; next: verify PR history")
    return prior, merge


def offline_sbom_diff(changed, uncertain):
    return bool(changed) and not uncertain and all(path in SBOM_OFFLINE_PATHS for path in changed)


def integration_test_sbom_diff(changed, uncertain):
    return bool(changed) and not uncertain and all(
        path != COMMAND_REFERENCE_SOURCE and SBOM_TEST_PATH.fullmatch(path) for path in changed
    )


def draft_can_defer_sbom(root, base, head, merge, changed, uncertain):
    offline = offline_sbom_diff(changed, uncertain)
    integration = integration_test_sbom_diff(changed, uncertain)
    if not (offline or integration):
        return False
    # check.yml tests the merge candidate, but sbom.yml inventories the head.
    # Compare each exact tree against the event base. The ordinary candidate
    # selection above uses the common ancestor and also has to agree.
    eligible = offline_sbom_diff if offline else integration_test_sbom_diff
    if not eligible(*git_changes(base, head, root)):
        return False
    if integration and not eligible(*git_changes(base, merge, root)):
        return False
    if integration and git(root, "ls-tree", "--full-tree", base, "--", ".github/workflows/sbom.yml") != (
            f"100644 blob {SBOM_WORKFLOW_BLOB}\t.github/workflows/sbom.yml\n"):
        return False
    # A Dockerfile-specific ignore overrides the shared root ignore. Require
    # the exact final exclusions so subsequent negations cannot override them.
    ignores = git(root, "ls-tree", "--full-tree", base, "--", ".dockerignore",
                  "Dockerfile.dockerignore", "crates/music-worker/Dockerfile.dockerignore")
    if not re.fullmatch(r"100644 blob [0-9a-f]{40}\t\.dockerignore\n", ignores):
        return False
    ignore = git(root, "show", f"{base}:.dockerignore", binary=True)
    rules = SBOM_TEST_IGNORE_RULES + SBOM_OFFLINE_PATHS if integration else SBOM_OFFLINE_PATHS
    return ignore.endswith(("\n" + "\n".join(rules) + "\n").encode("ascii"))


def workflow_selection(changed, uncertain):
    jobs = selection(changed, uncertain)
    nextest = any(path in NEXTEST_INPUTS for path in (*changed, *uncertain))
    fuzz = fuzz_selected(changed, uncertain)
    full = (bool(uncertain) or not changed
            or any(classify(path) == ALL_JOBS for path in changed))
    if full:
        return dict.fromkeys(OUTPUTS, True) | {
            DOCS: jobs[DOCS], NEXTEST: nextest, WORKER_DRIFT_ONLY: False, FUZZ: fuzz,
        }

    jobs[WORKER_DRIFT_ONLY] = all(
        path.startswith(RUST_WORKER_PREFIXES) and path.endswith(".rs")
        and path not in WORKER_RUST_INPUTS and Path(path).parent != Path("crates/core/src")
        for path in changed)
    jobs[VOICE] = voice_selected(changed)
    jobs[DB_COMPAT] = jobs[MIGRATIONS] = db_compat_selected(changed)
    # test_workflows.py reads this guide. Keep its suite on every code change
    # and on edits of that guide. The remaining source-level suites still
    # run, including the independent docs and workflow-contract guards.
    jobs[WORKFLOW_FIXTURES] = any(
        not is_docs(path) or Path(path).suffix != ".md" or path == "docs/ci-speed-rollout.md"
        for path in changed)
    jobs[NEXTEST] = nextest
    jobs[FUZZ] = fuzz
    return jobs


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-ref", required=True)
    parser.add_argument("--head-ref", required=True)
    parser.add_argument("--merge-ref", help="exact GitHub candidate merge commit")
    parser.add_argument("--pr-draft", action="store_true", help="allow verified draft-only SBOM deferral")
    parser.add_argument("--root", type=Path, default=ROOT, help="checkout containing the commits")
    parser.add_argument("--job", choices=OUTPUTS,
                        default=None,
                        help="print only this job's selection (default: all)")
    args = parser.parse_args(argv)
    if args.pr_draft and args.merge_ref is None:
        parser.error("--pr-draft requires --merge-ref")
    try:
        base, head = args.base_ref, args.head_ref
        if args.merge_ref is not None:
            base, head = pr_comparison(args.root, base, head, args.merge_ref)
        changed, uncertain = git_changes(base, head, args.root)
        jobs = workflow_selection(changed, uncertain)
        if args.pr_draft and draft_can_defer_sbom(
                args.root, args.base_ref, args.head_ref, args.merge_ref, changed, uncertain):
            jobs[SUPPLY] = False
    except subprocess.CalledProcessError as exc:
        # Undecidable diff (shallow clone, missing ref): fail closed.
        print(f"job-inputs: git diff failed ({exc.returncode}); "
              "selecting full jobs; next: verify the refs exist and "
              "re-run the selector", file=sys.stderr, flush=True)
        return 2
    except JobInputsError as exc:
        # Undecidable diff (stalled or unspawnable git): fail closed.
        print(f"{exc}; selecting full jobs", file=sys.stderr, flush=True)
        return 2
    if args.job is not None:
        print("true" if jobs[args.job] else "false")
    else:
        for job in OUTPUTS:
            print(f"{job}={'true' if jobs[job] else 'false'}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
