"""Behavior guards for the workflows and the policy scanners CI relies on."""


from contextlib import nullcontext
from copy import deepcopy
from pathlib import Path
import json
import re
import sys
import tempfile
import tomllib
import unittest
from unittest.mock import Mock, patch

import yaml

ROOT = Path(__file__).resolve().parents[2]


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


class WorkflowTests(unittest.TestCase):
    def test_cargo_deny_keeps_transitive_unmaintained_advisories(self):
        config = tomllib.loads((ROOT / "deny.toml").read_text())
        self.assertEqual(config["advisories"]["unmaintained"], "all")

    def setUp(self):
        self.workflows = load_workflows()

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

    def test_backfill_quarantine_matches_rust_sources(self):
        current = {}
        for suite in BACKFILL_QUARANTINE_SUITES:
            current.update(ignored_test_reasons(suite))
        self.assertEqual(backfill_quarantine_errors(BACKFILL_QUARANTINE, current), [])

    def test_staging_migrate_source_checkout_does_not_persist_credentials(self):
        steps = self.workflows["staging-migrate.yml"]["jobs"]["apply"]["steps"]
        source = next(s for s in steps if str(s.get("uses", "")).startswith("actions/checkout@")
                      and s.get("with", {}).get("ref") == "${{ inputs.source_sha }}")
        self.assertEqual(source["with"]["persist-credentials"], "false")

    def test_pr_size_runs_are_serialized_per_pull_request(self):
        concurrency = self.workflows["pr-size.yml"]["concurrency"]
        self.assertEqual(concurrency["group"], "pr-size-${{ github.event.pull_request.number }}")
        self.assertEqual(concurrency["cancel-in-progress"], "true")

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

    def test_production_deploys_one_at_a_time_from_main_only(self):
        workflow = self.workflows["deploy-production.yml"]
        self.assertEqual(workflow["on"]["push"], {"branches": ["main"]})
        self.assertEqual(set(workflow["on"]), {"push", "workflow_dispatch"})
        self.assertEqual(workflow["concurrency"],
                         {"group": "two-bot-production", "cancel-in-progress": "false"})
        for name in ("changes", "deploy"):
            self.assertIn("github.ref == 'refs/heads/main'", workflow["jobs"][name]["if"], name)

    def test_production_keeps_secrets_out_of_checkouts_and_shared_env(self):
        workflow = self.workflows["deploy-production.yml"]
        self.assertEqual(workflow["permissions"]["contents"], "read")
        self.assertNotIn("secrets.", str(workflow.get("env", "")))
        for name, job in workflow["jobs"].items():
            self.assertNotIn("secrets.", str(job.get("env", "")), f"{name}: job-level secret")
            self.assertNotIn("secrets", job, f"{name}: no inherited secrets")
            for step in job["steps"]:
                if str(step.get("uses", "")).startswith("actions/checkout@"):
                    self.assertEqual(step["with"]["persist-credentials"], "false", name)

    def test_production_migration_failure_blocks_the_deploy(self):
        jobs = self.workflows["deploy-production.yml"]["jobs"]
        self.assertEqual(jobs["migrate_apply"]["needs"], "migrate_plan")
        self.assertIn("pending == 'true'", jobs["migrate_apply"]["if"])
        deploy = jobs["deploy"]
        self.assertEqual(deploy["needs"], ["changes", "migrate_plan", "migrate_apply"])
        # A failed migration job must not read as "skipped": only success or a
        # genuine skip (nothing pending) lets the new code serve.
        for job in ("migrate_plan", "migrate_apply"):
            self.assertIn(f"needs.{job}.result == 'success'", deploy["if"])
            self.assertIn(f"needs.{job}.result == 'skipped'", deploy["if"])
            self.assertNotIn(f"needs.{job}.result != ", deploy["if"])
        self.assertEqual(jobs["rollback"]["needs"], "deploy")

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


if __name__ == "__main__":
    unittest.main()
