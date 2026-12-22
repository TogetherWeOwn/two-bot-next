from contextlib import nullcontext
from copy import deepcopy
from pathlib import Path
import ast
import json
import re
import shutil
import subprocess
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
    if len(names) != len(marks):
        raise ValueError(
            f"{path.name}: discovered {len(names)} of {len(marks)} ignored test functions; "
            "extend the scanner for the unsupported declaration",
        )
    return names


BACKFILL_QUARANTINE = {
    "audit_log_pagination_limit_1_to_100_before_after_covers_45d_window": "TOG-22948",
    "audit_log_requests_ride_rate_limit_client_never_direct_rest": "TOG-22948",
    "audit_cursor_persists_per_window_and_resumes_mid_window": "TOG-22948",
    "audit_rows_hold_ids_timestamps_enums_only": "TOG-22948",
    "audit_429_retry_after_pauses_without_losing_place": "TOG-22948",
    "event_users_paginate_through_rate_limit_client_with_max_100": "TOG-22951",
    "reaction_users_paginate_through_rate_limit_client": "TOG-22951",
    "pins_list_through_rate_limit_client_persists_metadata_only": "TOG-22951",
    "blocklisted_users_skipped_for_per_user_rows_while_aggregates_keep_counting": "TOG-22951",
    "persisted_rows_hold_ids_timestamps_enums_only": "TOG-22951",
    "resume_continues_from_persisted_cursors_per_family": "TOG-22951",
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
    return {name: reason for name, reason in reasons.items() if "quarantined red" in reason}


def backfill_quarantine_errors(pinned, current):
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

    def test_onboarding_mode_reports_the_mode_the_bot_parses_and_never_the_value(self):
        def var(text, kind="plain_text"):
            return {"name": "TWO_ONBOARDING_MODE", "type": kind, "text": text}

        secret = "private-marker-mode"
        cases = (
            ([], "legacy", "unset"),
            ([var("")], "legacy", "plain_text"),
            ([var("legacy")], "legacy", "plain_text"),
            ([var("session")], "session", "plain_text"),
            ([var("anchor")], "anchor", "plain_text"),
            ([var(secret)], "unknown", "invalid"),
            ([var(" session")], "unknown", "invalid"),
            ([var("Session")], "unknown", "invalid"),
            ([{"name": "TWO_ONBOARDING_MODE", "type": "secret_text"}], "unknown", "unreadable"),
            ([var(secret, "json")], "unknown", "unreadable"),
            ([{"name": "TWO_ONBOARDING_MODE", "type": "plain_text"}], "unknown", "unreadable"),
            ([var("session"), var("anchor")], "unknown", "ambiguous"),
            ([{"type": "plain_text", "text": "session"}], "unknown", "unidentified"),
            *(([var("session") | {"name": name}], "unknown", "unidentified") for name in ("", 42, ["x"], None)),
            ([var("session"), {"type": "plain_text", "text": secret}], "unknown", "unidentified"),
            ([{"name": "UNRELATED", "type": "plain_text", "text": "x"}], "legacy", "unset"),
            ([{"name": "UNRELATED", "type": "secret_text"}, var("anchor")], "anchor", "plain_text"),
        )
        for extra, effective, basis in cases:
            provider = deepcopy(self.fixture["provider"])
            version = next(value for key, value in provider.items() if "/versions/" in key)
            version["resources"]["bindings"].extend(extra)
            with self.subTest(extra=extra):
                report = self.status.provider_sample(Mock(api=provider.__getitem__), "c" * 32)
                self.assertEqual(report["worker"]["onboarding_mode"], {"effective": effective, "basis": basis})
                self.assertNotIn(secret, json.dumps(report))
                self.assertNotIn("private-marker-that-must-not-print", json.dumps(report))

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

    def test_running_mode_comes_only_from_the_active_running_version(self):
        version = "11111111-1111-1111-1111-111111111111"
        owner = {"deploymentId": version, "phase": "active", "epoch": 49, "actor": "private-marker"}
        unset = {"effective": "legacy", "basis": "unset"}
        unreadable = {"effective": "unknown", "basis": "unreadable"}
        cases = (
            ({"onboardingMode": "session"}, unreadable, "session", "runtime"),
            ({"onboardingMode": "anchor"}, unreadable, "anchor", "runtime"),
            ({"onboardingMode": "legacy"}, unset, "legacy", "runtime"),
            ({"onboardingMode": "invalid"}, unreadable, "unknown", "runtime_invalid"),
            ({"onboardingMode": "private-marker-mode"}, unreadable, "unknown", "runtime_unavailable"),
            ({"onboardingMode": ["session"]}, unreadable, "unknown", "runtime_unavailable"),
            ({}, unreadable, "unknown", "runtime_unavailable"),
            ({"onboardingMode": "session"}, unset, "unknown", "binding_conflict"),
            ({"onboardingMode": "session", "running": False}, unreadable, "unknown", "not_running"),
            ({"onboardingMode": "session", "running": False, "owner": owner | {"phase": "fenced"}},
             unreadable, "unknown", "not_running"),
            ({"onboardingMode": "session", "running": False, "owner": None}, unreadable, "unknown", "not_running"),
        )
        for patch, binding, effective, basis in cases:
            state = {"deploymentId": version, "running": True, "owner": owner} | patch
            with self.subTest(patch=patch, binding=binding):
                projected = self.status.ownership_projection(state, version, binding)
                self.assertEqual(projected["onboarding_mode"], {"effective": effective, "basis": basis})
                self.assertNotIn("private-marker", json.dumps(projected))
        stale = {"deploymentId": "22222222-2222-2222-2222-222222222222", "running": True, "owner": owner,
                 "onboardingMode": "session"}
        with self.assertRaisesRegex(self.status.GateError, "ownership_deployment_mismatch"):
            self.status.ownership_projection(stale, version, unreadable)
        with self.assertRaisesRegex(self.status.GateError, "ownership_target_mismatch"):
            self.status.ownership_projection(stale | {"deploymentId": version, "owner": owner | {"deploymentId": "old"}},
                                             version, unreadable)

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
        self.assertEqual(report["ownership"], {"phase": "active", "epoch": 49, "running": True, "owner_actor": "redacted",
                                               "onboarding_mode": {"effective": "unknown", "basis": "runtime_unavailable"}})
        self.assertEqual(report["worker"]["onboarding_mode"], {"effective": "legacy", "basis": "unset"})
        for private in ("private-marker", account):
            self.assertNotIn(private, json.dumps(report))
        version = next(key for key in after if "/versions/" in key)
        after[version]["resources"]["bindings"].append(
            {"name": "TWO_ONBOARDING_MODE", "type": "plain_text", "text": "session"})
        with self.assertRaisesRegex(status.GateError, "provider_state_drift"):
            observe()
        after[version]["resources"]["bindings"].pop()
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
        self.assertEqual(profile["junit"]["path"], "junit.xml")
        self.assertEqual(profile.get("retries"), 1)
        self.assertIs(profile.get("fail-fast"), False)


def named_step(job, name):
    return next(s for s in job["steps"] if s.get("name") == name)


class WorkflowRuleTests(unittest.TestCase):
    def setUp(self):
        self.workflows = load_workflows()

    def test_music_deploy_requires_ci_jobs_that_exist(self):
        guard = self.workflows["deploy-music-production.yml"]["jobs"]["guard"]["steps"][0]["run"]
        required = re.search(r"REQUIRED_CHECKS = \(([^)]*)\)", guard).group(1)
        names = {job.get("name") for job in self.workflows["ci.yml"]["jobs"].values()}
        for check in re.findall(r'"([^"]+)"', required):
            self.assertIn(check, names, f"ci.yml has no job named {check!r}; music deploys could never admit")

    def test_music_deploys_never_run_install_scripts(self):
        for name in ("deploy-music-production.yml", "deploy-music-staging.yml", "music-staging-b3-probe.yml"):
            for job in self.workflows[name]["jobs"].values():
                for step in job.get("steps", []):
                    if "npm ci" in step.get("run", ""):
                        self.assertIn("--ignore-scripts", step["run"], name)

    def test_music_listener_read_keeps_one_byte_beyond_the_gate_limit(self):
        gate = (ROOT / "scripts/ci/music_gate.py").read_text(encoding="utf-8")
        limit = int(re.search(r"^LISTENER_LIMIT = (\d+)$", gate, re.MULTILINE).group(1))
        run = self.workflows["deploy-music-staging.yml"]["jobs"]["qualify"]["steps"]
        script = "\n".join(step.get("run", "") for step in run)
        self.assertIn(f"grep '^{{\"listener\"' | head -c {limit + 1} > \"$scratch/listener\"", script)
        self.assertIn("set -euo pipefail", script)

    def test_music_qualification_hears_each_rooms_own_player_and_always_disarms(self):
        armed, cleanup = self.workflows["deploy-music-staging.yml"]["jobs"]["qualify"]["steps"][3:5]
        self.assertEqual(cleanup["if"], "always() && (inputs.joins == '0' || steps.armed.outputs.uploaded == 'true')")
        # Synthetic Cloudflare, Discord and Docker: a listener hears only the player it names, and only in its own room.
        stub = f"#!{sys.executable}\n" + """
import json, os, sys
from pathlib import Path
name, args, path = Path(sys.argv[0]).name, sys.argv[1:], Path(os.environ["WORLD"])
world = json.loads(path.read_text())
if name == "python3" and args[0] != "scripts/music-deploy.py":
    os.execv(sys.executable, [sys.executable, *args])
elif name == "python3":
    world["checks"].append(args[1:])
elif name == "openssl":
    print("ab" * 32)
elif name == "npx":
    world["uploads"].append({"args": args, "secrets": json.loads(Path(args[args.index("--secrets-file") + 1]).read_text())})
    Path(os.environ["WRANGLER_OUTPUT_FILE_PATH"]).write_text(json.dumps(
        {"type": "deploy", "worker_name": "two-music-staging", "targets": ["https://two-music-staging.synthetic.workers.dev"]}))
elif name == "docker" and args[0] == "run":
    world["listeners"][args[args.index("--name") + 1]] = {k: os.environ[f"MUSIC_{k}"] for k in ("DISCORD_TOKEN", "CHANNEL_ID", "LISTEN_FOR")}
elif name == "docker" and args[0] == "inspect":
    print("true")
elif name == "docker" and args[0] == "logs":
    print('{"message":"music listener ready"}')
    print(json.dumps({"listener": world["listeners"][args[1]].get("result")}))
elif name == "curl":
    token = sys.stdin.read().split()[-1].strip('"') if "--config" in args else None
    answer, status = {}, 200
    hist = {"le_ms": [21, 25, 30, 40, 60, 100, 250], "n": [49, 0, 0, 0, 0, 0, 0, 0], "max_us": 20500}
    def play(slot, room):
        player = world["ids"][world["uploads"][-1]["secrets"][f"MUSIC_BOT_TOKEN_{slot}"]]
        for listener in world["listeners"].values():
            if listener["CHANNEL_ID"] == room:
                heard = [slot] if listener["LISTEN_FOR"] == player and listener["DISCORD_TOKEN"] != world["deaf"] else []
                listener["result"] = {"ok": True, "close_4017": 0, "joins_heard": len(heard), "heard_ssrcs": heard,
                                      "media_datagrams": 50 * len(heard), "arrival": hist}
        return json.dumps({"self_deaf": True, "opus_frames_sent": 50, "close_4017": 0, "media_datagrams": 0, "ssrc": slot, "start_to_audio_ms": 90,
                           "cadence": {"counters": {"frames_sent": 50, "frames_expected": 50, "underruns": 0}, "gap": hist}})
    if args[-1].endswith("/users/@me"):
        print(json.dumps({"id": world["ids"][token]}))
    elif args[-1].endswith("/voice-states/@me"):
        answer, status = ({"channel_id": "1"}, 200) if token == world["in_voice"] else ({"code": 10065}, 404)
    elif not token:
        status = 401
    elif args[-1].endswith("/smoke?receive=2"):
        rooms = world["uploads"][-1]["secrets"]["MUSIC_SMOKE_CHANNEL_ID"].split(",")
        answer = {"fourth_refused": True, "exit_confirmed": True, "sessions": [
            {"identity": slot, "epoch": epoch, "room": room, **({"receipt": play(slot, room)} if played else {})}
            for slot, epoch, room, played in zip((1, 2, 3, 1), (1, 1, 1, 2), rooms, (True, True, False, False))]}
    else:
        answer = {"receipt": play(1, world["uploads"][-1]["secrets"]["MUSIC_SMOKE_CHANNEL_ID"]), "stop_confirmed": True}
    if "--output" in args:
        Path(args[args.index("--output") + 1]).write_text(json.dumps(answer))
        print(status)
path.write_text(json.dumps(world))
"""
        rooms = [f"20000000000000000{i}" for i in range(1, 5)]
        ids = {token: f"50000000000000000{i}" for i, token in enumerate(("S1", "S2", "S3", "Reserved01"), 1)}
        staffed = {"music-listener-1": ("Reserved01", rooms[0], ids["S1"]), "music-listener-2": ("S3", rooms[1], ids["S2"])}
        for case, soak, world, passed in (
            ("both rooms heard", "", {}, True), ("second room silent", "", {"deaf": "S3"}, False),
            ("S3 already in voice", "", {"in_voice": "S3"}, False), ("one-room soak", "1", {}, True),
        ):
            with self.subTest(case), tempfile.TemporaryDirectory() as directory:
                temp = Path(directory)
                (temp / "wrangler").mkdir()
                shutil.copy(ROOT / "wrangler/music.wrangler.toml", temp / "wrangler")
                (temp / "scripts").symlink_to(ROOT / "scripts")
                for name in ("curl", "docker", "npx", "openssl", "python3", "sleep"):
                    (temp / name).write_text(stub)
                    (temp / name).chmod(0o755)
                state = temp / "world"
                state.write_text(json.dumps({"ids": ids, "deaf": None, "in_voice": None, "checks": [], "uploads": [], "listeners": {}, **world}))
                env = {**dict.fromkeys([*armed["env"], *cleanup["env"]], "synthetic"), "PATH": f"{temp}:/usr/bin:/bin", "TMPDIR": directory,
                       "WORLD": str(state), "GITHUB_SHA": "a" * 40, "GITHUB_RUN_ID": "1", "GITHUB_OUTPUT": str(temp / "output"),
                       "GITHUB_STEP_SUMMARY": str(temp / "summary"), "WRANGLER_OUTPUT_FILE_PATH": str(temp / "wrangler.jsonl"),
                       "MUSIC_BOT_TOKEN_1": "disarmed" if soak else "S1", "MUSIC_BOT_TOKEN_2": "S2", "MUSIC_BOT_TOKEN_3": "S3",
                       "POOL3_RESERVED01_TOKEN": "" if soak else "Reserved01", "MUSIC_GUILD_ID": "100000000000000001",
                       "MUSIC_SMOKE_CHANNEL_ID": rooms[0], "SATURATION_CHANNELS": "" if soak else ",".join(rooms[1:]),
                       "JOINS": "1", "SOAK_SECONDS": soak or "0", "INSTANCE_TYPE": ""}
                def step(script):
                    return subprocess.run(["bash", "-e", "-c", script], cwd=temp / "wrangler", env=env, capture_output=True, text=True, timeout=60)
                run = step(armed["run"])
                self.assertEqual(run.returncode, 0 if passed else 1, run.stdout + run.stderr)
                ran = json.loads(state.read_text())
                self.assertEqual(ran["checks"][0], ["qualify", "--production-holds", "1" if soak else "0"])
                if world.get("in_voice"):
                    self.assertEqual((ran["uploads"], (temp / "output").exists()), ([], False), "nothing is armed, so nothing needs disarming")
                    continue
                self.assertEqual((temp / "output").read_text(), "uploaded=true\n")
                self.assertEqual([ran["uploads"][0]["secrets"][f"MUSIC_BOT_TOKEN_{n}"] for n in (1, 2, 3)],
                                 ["S2", "disarmed", "disarmed"] if soak else ["S1", "S2", "disarmed"], "a listener's token never reaches Cloudflare")
                self.assertEqual({name: tuple(listener.values())[:3] for name, listener in ran["listeners"].items()},
                                 {"music-listener": ("S3", rooms[0], ids["S2"])} if soak else staffed)
                summary = json.loads((temp / "summary").read_text().replace("```json", "").replace("```", ""))
                self.assertIs(summary["pass"], passed)
                self.assertEqual(summary["soak"]["seconds"] if soak else summary["listeners_matched"], 1 if soak or not passed else 2)
                disarmed = step(cleanup["run"])
                self.assertEqual(disarmed.returncode, 0, disarmed.stderr)
                ran = json.loads(state.read_text())
                self.assertEqual({v for k, v in ran["uploads"][1]["secrets"].items() if k.startswith("MUSIC_BOT_TOKEN_")}, {"disarmed"})
                self.assertIn("MUSIC_POOL_SIZE:0", ran["uploads"][1]["args"])
                self.assertEqual((ran["checks"][-1][0], ran["checks"][-1][-2:]), ("live", ["--pool", "0"]))

    def test_release_never_cancels_or_drops_a_queued_release(self):
        concurrency = self.workflows["release.yml"]["concurrency"]
        self.assertEqual(concurrency["cancel-in-progress"], "false")
        self.assertEqual(concurrency.get("queue"), "max")

    def test_release_announcement_never_fails_a_published_release(self):
        job = self.workflows["release.yml"]["jobs"]["announce_discord"]
        self.assertEqual(named_step(job, "Announce release on Discord")["continue-on-error"], "true")

    def test_pr_size_runs_no_pull_request_code(self):
        workflow = self.workflows["pr-size.yml"]
        self.assertIn("pull_request_target", workflow["on"])
        for name, job in workflow["jobs"].items():
            for step in job.get("steps", []):
                self.assertFalse(str(step.get("uses", "")).startswith("actions/cache"), name)
                self.assertNotRegex(step.get("run", ""), r"\b(?:npm|pnpm|yarn|cargo|pip|make)\s", name)

    def test_ci_imports_build_cache_only_on_mains_chain(self):
        container = self.workflows["ci.yml"]["jobs"]["container"]
        scope = next(s for s in container["steps"] if s.get("id") == "cache_scope")
        build = next(s for s in container["steps"] if s.get("id") == "build")
        for key in ("cache-from", "cache-to"):
            self.assertIn("steps.cache_scope.outputs.trusted-cache == 'true'", build["with"][key])
        cases = (("pull_request", "main", "refs/pull/1/merge", "true"),
                 ("pull_request", "feature", "refs/pull/1/merge", "false"),
                 ("push", "", "refs/heads/main", "true"),
                 ("push", "", "refs/heads/feature", "false"),
                 ("workflow_dispatch", "", "refs/heads/Main", "false"))
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "output"
            for event, base, ref, trusted in cases:
                output.write_text("")
                env = {"PATH": "/usr/bin:/bin", "GITHUB_OUTPUT": str(output), "CACHE_EVENT": event,
                       "CACHE_BASE_REF": base, "CACHE_REF": ref}
                subprocess.run(["bash", "-c", scope["run"]], env=env, check=True, timeout=30)
                self.assertEqual(output.read_text(), f"trusted-cache={trusted}\n", (event, base, ref))

    def test_slow_burn_tracker_keeps_its_five_minute_cadence(self):
        self.assertEqual(self.workflows["slow-burn-tracker.yml"]["on"]["schedule"], [{"cron": "*/5 * * * *"}])

    def test_slow_burn_fixture_proofs_hold_no_staging_bearer(self):
        fixture = self.workflows["slow-burn-tracker.yml"]["jobs"]["fixture"]
        self.assertNotIn("environment", fixture)
        secrets = set(re.findall(r"secrets\.(\w+)", yaml.safe_dump(fixture)))
        self.assertLessEqual(secrets, {"GITHUB_TOKEN"})
        self.assertNotIn("vars.", yaml.safe_dump(fixture))

    def test_slow_burn_ring_is_restored_and_saved_in_separate_steps(self):
        tracker = self.workflows["slow-burn-tracker.yml"]["jobs"]["tracker"]
        uses = [str(s.get("uses", "")).split("@")[0] for s in tracker["steps"]]
        self.assertNotIn("actions/cache", uses, "a full cache step saves the stale ring in its post phase")
        self.assertIn("actions/cache/restore", uses)
        save = next(s for s in tracker["steps"] if str(s.get("uses", "")).startswith("actions/cache/save@"))
        self.assertNotIn("restore-keys", save["with"])

    def test_periodic_readers_only_observe_the_staging_window(self):
        for workflow, job in (("slow-burn-tracker.yml", "tracker"), ("synthetic-user-flow.yml", "staging")):
            job = self.workflows[workflow]["jobs"][job]
            self.assertEqual(job["environment"]["deployment"], "false", workflow)
            calls = [line for step in job["steps"] for line in step.get("run", "").splitlines()
                     if "staging-use" in line]
            self.assertEqual(calls, ["node wrangler/scripts/staging-use.mjs observe"], workflow)

    def test_staging_migrate_refusal_fails_the_job(self):
        jobs = self.workflows["staging-migrate.yml"]["jobs"]
        for name in ("plan", "apply"):
            run = named_step(jobs[name], "Run")
            self.assertEqual(run["shell"], "bash", name)
            self.assertTrue(run["run"].startswith("set -o pipefail\n"), name)

    def test_music_b3_probe_runs_only_reviewed_revisions_from_main_and_always_disarms(self):
        workflow = self.workflows["music-staging-b3-probe.yml"]
        self.assertEqual(set(workflow["on"]), {"workflow_dispatch"})
        self.assertEqual(workflow["on"]["workflow_dispatch"]["inputs"]["revision"]["type"], "choice")
        self.assertEqual(workflow["concurrency"]["group"], "deploy-music")
        job = workflow["jobs"]["probe"]
        self.assertEqual(job["if"], "github.ref == 'refs/heads/main' && github.ref_protected && github.run_attempt == 1")
        armed, disarm = job["steps"][3], job["steps"][4]
        self.assertIn('[[ $(python3 ../scripts/ci/music_candidate.py "$REVISION") == "$commit" ]]', armed["run"])
        self.assertLess(armed["run"].index("music_candidate.py"), armed["run"].index("uploaded=true"))
        # The armed window opens after the listener image is built, and the cases start only with time left in it.
        self.assertLess(armed["run"].index("docker build"), armed["run"].index("deadline=$(("))
        self.assertLess(armed["run"].index("deadline - $(date +%s) < 10 * 60"), armed["run"].index("b3-run.mjs run"))
        self.assertEqual(disarm["if"], "always() && steps.armed.outputs.uploaded == 'true'")
        self.assertIn("--config music.wrangler.toml --env staging", disarm["run"])
        self.assertIn("--pool 0", disarm["run"])
        self.assertIn("node staging/b3-run.mjs restore", disarm["run"])
        self.assertNotIn("DELETE", disarm["run"], "cleanup restores the journaled snapshot, never an unconditional delete")
        # Cleanup names the listener from its own token, never from the journal, and a failed lookup must not skip disarming.
        self.assertEqual(disarm["env"]["LISTENER_TOKEN"], "${{ secrets.MUSIC_STAGING_S3_TOKEN }}")
        self.assertIn("| jq -er '.id') || member=\"\"", disarm["run"])
        self.assertIn('--arg member "$member"', disarm["run"])
        self.assertLess(disarm["run"].index("b3-run.mjs restore"), disarm["run"].index("--pool 0"))

    def test_music_b3_probe_cleanup_reaches_the_armed_probe_and_disarms_whatever_happens(self):
        steps = self.workflows["music-staging-b3-probe.yml"]["jobs"]["probe"]["steps"]
        armed, cleanup = steps[3]["run"], steps[4]
        written = armed.index('> "$RUNNER_TEMP/b3-probe-access.json"')
        self.assertLess(armed.index("umask 077"), written, "only this user can read the probe's key")
        self.assertLess(written, armed.index("b3-run.mjs run"), "a run cut off at any point leaves cleanup its access")
        self.assertNotRegex("".join(line for line in armed.splitlines() if "GITHUB_" in line), "MUSIC_SMOKE_AUTH|probe-access")
        # Cleanup stops every process with the journal in its environment, so the armed step's all have it and cleanup's shell does not.
        self.assertEqual(steps[3]["env"]["B3_JOURNAL"], "${{ runner.temp }}/b3-journal.json")
        self.assertNotIn("B3_JOURNAL", cleanup["env"])
        # Every command that would leave the machine is a stub: node keeps what the runner was given and exits as told.
        stub = """#!/bin/bash
        case ${0##*/} in
          curl) cat > /dev/null; echo '{"id": "3"}' ;;
          openssl) echo disarmed-key ;;
          grep) echo "$LEFT" ;;
          sleep) ;;
          node) printf '%s\\n' "$*" "$PROBE_URL" "$PROBE_KEY" "$B3_FIXTURE" > "$RUNNER_TEMP/node"; exit "$CLEANED" ;;
          *) echo "$*" >> "$RUNNER_TEMP/deployed" ;;
        esac
        """
        access = {"url": "https://two-music-staging.synthetic.workers.dev", "key": "ab" * 32}
        # No process has this ID, so it cannot be stopped and every look still finds it.
        stuck = "/proc/4194305/environ"
        for given, cleaned, left in ((access, 0, ""), (access, 1, ""), (None, 1, ""), (access, 0, stuck)):
            with self.subTest(access=bool(given), cleaned=cleaned, left=left), tempfile.TemporaryDirectory() as directory:
                temp = Path(directory)
                for name in ("curl", "openssl", "node", "npx", "python3", "grep", "sleep"):
                    (temp / name).write_text(stub)
                    (temp / name).chmod(0o755)
                if given:
                    (temp / "b3-probe-access.json").write_text(json.dumps(given))
                env = {**dict.fromkeys(cleanup["env"], "synthetic"), "ROOM": "1", "OTHER": "2", "PATH": f"{temp}:/usr/bin:/bin",
                       "RUNNER_TEMP": str(temp), "TMPDIR": str(temp), "GITHUB_SHA": "a" * 40, "GITHUB_RUN_ID": "1", "CLEANED": str(cleaned), "LEFT": left}
                run = subprocess.run(["bash", "-e", "-c", cleanup["run"]], env=env, capture_output=True, text=True, timeout=30)
                self.assertEqual(run.returncode, 1 if left else cleaned, run.stderr)
                self.assertEqual("could not be stopped" in run.stdout, bool(left))
                command, url, key, fixture = (temp / "node").read_text().splitlines()
                self.assertEqual(command, "staging/b3-run.mjs restore")
                self.assertEqual((url, key), (access["url"], access["key"]) if given else ("", ""))
                self.assertEqual(json.loads(fixture), {"guild": "synthetic", "room": "1", "other": "2", "member": "3"})
                deployed = (temp / "deployed").read_text()
                self.assertIn("--var MUSIC_POOL_SIZE:0", deployed)
                self.assertIn("music-deploy.py live --env staging", deployed)
                self.assertFalse((temp / "b3-probe-access.json").exists())
                self.assertNotIn(access["key"], run.stdout + run.stderr + deployed)

    def test_staging_migrate_is_main_only_and_apply_follows_a_green_plan(self):
        jobs = self.workflows["staging-migrate.yml"]["jobs"]
        for job in jobs.values():
            self.assertTrue(job["if"].startswith("github.ref == 'refs/heads/main'"))
        for name in ("claim", "apply"):
            self.assertIn("inputs.mode == 'apply'", jobs[name]["if"])
        self.assertEqual(jobs["apply"]["needs"], ["plan", "claim"])
        self.assertEqual(jobs["plan"]["environment"], "staging-migrate-plan")
        self.assertEqual(jobs["apply"]["environment"], "staging-migrate-apply")

    def test_staging_migrate_apply_cannot_skip_its_plan_provenance(self):
        jobs = self.workflows["staging-migrate.yml"]["jobs"]
        upload = named_step(jobs["plan"], "Upload plan manifest")
        self.assertEqual(upload["with"]["retention-days"], "14")
        fetch = named_step(jobs["apply"], "Fetch producing plan manifest")
        self.assertNotIn("continue-on-error", fetch)
        self.assertEqual(fetch["with"]["run-id"], "${{ inputs.plan_run_id }}")

    def test_voice_synthetic_consumer_never_sees_the_control_token(self):
        workflow = self.workflows["voice-synthetic.yml"]
        self.assertNotIn("STAGING_OWNERSHIP_CONTROL_TOKEN", yaml.safe_dump(workflow["jobs"]["synthetic"]))
        for step in workflow["jobs"]["synthetic"]["steps"]:
            if "VOICE_SYNTHETIC_REQUIRED" in step.get("run", ""):
                self.assertIn("${VOICE_SYNTHETIC_REQUIRED:-true}", step["run"], "a missing token must fail by default")

    def test_called_voice_synthetic_never_waits_on_or_releases_its_parents_window(self):
        workflow = self.workflows["voice-synthetic.yml"]
        group = workflow["concurrency"]["group"]
        self.assertIn("inputs.deploy_staging_call", group)
        self.assertIn("staging-voice-consumer-{0}', github.run_id", group)
        self.assertIn("!inputs.deploy_staging_call", workflow["jobs"]["staging-use-release"]["if"])

    def test_staging_voice_move_pins_the_bearer_to_the_live_transport_origin(self):
        steps = self.workflows["staging-voice-move.yml"]["jobs"]["verify-lease"]["steps"]
        pin = named_step({"steps": steps}, "Pin the staging Worker origin")["run"]
        live = (ROOT / "wrangler/scripts/staging-voice-move-live.mjs").read_text(encoding="utf-8")
        origin = re.search(r'STAGING_WORKER_ORIGINS = \["([^"]+)"', live).group(1)
        self.assertIn(f'[ "$STAGING_WORKER_URL" = "{origin}" ]', pin)
        prior = named_step({"steps": steps}, "Verify the prior rehearsal run")["run"]
        self.assertIn("main $GITHUB_SHA workflow_dispatch completed success 1 $GITHUB_REPOSITORY", prior)

    def test_release_profile_unwinds_so_handler_panics_stay_isolated(self):
        cargo = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
        self.assertEqual(cargo["profile"]["release"]["panic"], "unwind")

    def test_serde_json_keeps_insertion_order_for_legacy_metadata_bytes(self):
        cargo = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
        self.assertIn("preserve_order", cargo["workspace"]["dependencies"]["serde_json"]["features"])

    def test_toolchain_pin_matches_the_builder_image(self):
        channel = tomllib.loads((ROOT / "rust-toolchain.toml").read_text(encoding="utf-8"))["toolchain"]["channel"]
        self.assertRegex(channel, r"^\d+\.\d+\.\d+$", "a looser channel downloads a second toolchain in the builder")
        builder = (ROOT / "Dockerfile").read_text(encoding="utf-8").splitlines()[0]
        major_minor = channel.rsplit(".", 1)[0]
        self.assertTrue(builder.startswith(f"FROM rust:{major_minor}-"), builder)

    def test_ci_checkers_bound_every_child_wait(self):
        for path in ("scripts/check-docker-manifests.py", "scripts/check-migrations.py",
                     "scripts/ci/check-floor-guard.py"):
            tree = ast.parse((ROOT / path).read_text(encoding="utf-8"))
            calls = [node for node in ast.walk(tree) if isinstance(node, ast.Call)
                     and isinstance(node.func, ast.Attribute) and isinstance(node.func.value, ast.Name)
                     and node.func.value.id == "subprocess"]
            self.assertTrue(calls, path)
            for call in calls:
                self.assertIn("timeout", {kw.arg for kw in call.keywords}, f"{path}:{call.lineno}")

    def test_trivy_install_verifies_before_extracting_only_the_binary(self):
        lines = (ROOT / "scripts/install-trivy.sh").read_text(encoding="utf-8").splitlines()
        check = next(i for i, line in enumerate(lines) if "sha256sum --check --strict" in line)
        extract = next(i for i, line in enumerate(lines) if line.startswith("tar "))
        self.assertLess(check, extract)
        self.assertEqual(lines[extract], 'tar -xOzf "$download/$archive" -- trivy > "$bin/trivy"')
        for line in lines:
            self.assertNotRegex(line, r"\|\s*(?:ba)?sh\b|\b(?:ba)?sh\s+\"?\$download", "never run a downloaded installer")


if __name__ == "__main__":
    unittest.main()
