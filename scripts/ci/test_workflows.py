from contextlib import nullcontext
from copy import deepcopy
from pathlib import Path
from typing import cast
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
                status.verify_dispatch(env, case["event"], Mock(return_value=head), ref=status.PRODUCTION_TAG)
        settings, branches = (fixture[key] for key in ("github_production_environment", "github_branches"))
        status.environment_policy("true", Mock(side_effect=[settings, branches]))
        for policy in ({"name": "main", "type": "branch"}, {"name": "production-*", "type": "branch"},
                       {"name": "production-*"}, {"name": "*", "type": "tag"}):
            refused = Mock(side_effect=[settings, branches | {"branch_policies": [policy]}])
            with self.subTest(policy=policy), self.assertRaisesRegex(status.GateError, "production_environment_not_tags_only"):
                status.environment_policy("true", refused)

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

    def test_staging_migrate_source_checkout_does_not_persist_credentials(self):
        steps = self.workflows["staging-migrate.yml"]["jobs"]["apply"]["steps"]
        source = next(s for s in steps if str(s.get("uses", "")).startswith("actions/checkout@")
                      and s.get("with", {}).get("ref") == "${{ inputs.source_sha }}")
        self.assertEqual(source["with"]["persist-credentials"], "false")

    def test_production_deploys_one_at_a_time_from_a_production_tag_only(self):
        workflow = self.workflows["deploy-production.yml"]
        self.assertEqual(set(workflow["on"]), {"workflow_dispatch"})
        self.assertEqual(workflow["concurrency"],
                         {"group": "two-bot-production", "cancel-in-progress": "false"})
        for name in ("changes", "deploy", "rollback"):
            self.assertIn("startsWith(github.ref, 'refs/tags/production-')", workflow["jobs"][name]["if"], name)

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
        self.assertEqual(jobs["migrate_apply"]["needs"], ["changes", "migrate_plan", "live_check"])
        self.assertIn("pending == 'true'", jobs["migrate_apply"]["if"])
        deploy = jobs["deploy"]
        self.assertEqual(deploy["needs"], ["changes", "live_check", "migrate_apply"])
        for job in ("live_check", "migrate_apply"):
            self.assertIn(f"needs.{job}.result == 'success'", deploy["if"])
            self.assertNotIn(f"needs.{job}.result != ", deploy["if"])
        self.assertIn("needs.migrate_apply.result == 'skipped'", deploy["if"])
        self.assertNotIn("needs.live_check.result == 'skipped'", deploy["if"])
        self.assertEqual(jobs["rollback"]["needs"], "deploy")

    def test_only_production_deploys_and_rollbacks_leave_a_deployment_record(self):
        # The stable release finds the live commit in the ten newest records, so a job that only reads must not add one.
        records = {(workflow, name) for workflow, text in self.workflows.items() for name, job in text["jobs"].items()
                   if isinstance(environment := job.get("environment"), (str, dict))
                   and (environment if isinstance(environment, str) else environment["name"]) == "production"
                   and (isinstance(environment, str) or environment.get("deployment") != "false")}
        self.assertEqual(records, {("deploy-production.yml", "deploy"), ("deploy-production.yml", "rollback"),
                                   ("deploy-music-production.yml", "production")})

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

    def test_music_deploys_refuse_a_commit_that_loses_saved_queues(self):
        guard = self.workflows["deploy-music-production.yml"]["jobs"]["guard"]["steps"][0]["run"]
        floor = "42672a4ca8310d3bf000183af439db2499ac66b1"  # both halves of the saved queue: Worker #3365, player #3366
        older, newer = "d9347bda896f5139b7eb390fa7add2a5e20c8e09", "a" * 40
        base, unread, tagged = "repos/o/r", None, "c" * 40
        main, pulls, tags = ({"type": kind, "name": name} for kind, name in (
            ("branch", "main"), ("branch", "refs/pull/*/merge"), ("tag", "production-*")))
        production_tag = "refs/tags/production-20261228-180000"
        # GitHub's answers by path. A path without one fails the way `gh api` does.
        stub = f"""#!{sys.executable}
import json, os, sys
answers = json.loads(os.environ["ANSWERS"])
print(sys.argv[-1], file=open(os.environ["ASKED"], "a"))
sys.exit(1) if answers.get(sys.argv[-1]) is None else print(json.dumps(answers[sys.argv[-1]]))
"""

        def green(sha):
            run = {"id": 7, "run_number": 1, "event": "push", "head_sha": sha, "status": "completed",
                   "conclusion": "success", "check_suite_id": 9, "run_attempt": 1}
            answers = {f"{base}/compare/{sha}...main?per_page=1": {"status": "ahead"},
                       f"{base}/actions/workflows/ci.yml/runs?head_sha={sha}&event=push&per_page=100": {"workflow_runs": [run]},
                       f"{base}/actions/runs/7": run}
            jobs = []
            for number, name in enumerate(("Check", "worker check"), 1):
                job = {"name": name, "head_sha": sha, "conclusion": "success"}
                jobs.append(job | {"run_attempt": 1, "check_run_url": f"https://api.github.com/{base}/check-runs/{number}"})
                answers[f"{base}/check-runs/{number}"] = job | {"check_suite": {"id": 9}, "app": {"id": 15368}}
            answers[f"{base}/actions/runs/7/attempts/1/jobs?per_page=100&page=1"] = {"jobs": jobs}
            answers[f"{base}/compare/{tagged}...main?per_page=1"] = {"status": "ahead"}
            for environment, policies in (("staging", [main, pulls, tags]), ("production", [tags])):
                answers[f"{base}/environments/{environment}"] = {
                    "protection_rules": [{"type": "required_reviewers", "reviewers": [{}]}],
                    "deployment_branch_policy": {"custom_branch_policies": True}}
                answers[f"{base}/environments/{environment}/deployment-branch-policies"] = {"branch_policies": policies}
            return answers

        deploys = ("release", "staging", "production")
        cases = [(action, sha, answer, reason) for action in deploys for sha, answer, reason in (
            (floor, {"status": "identical"}, None),
            (newer, {"status": "ahead"}, None),
            (older, {"status": "behind"}, "loses saved queues"),
            (newer, {"status": "diverged"}, "loses saved queues"),
            (newer, {}, "loses saved queues"),
            (newer, unread, "failing closed"),
        )]
        # These upload no older player, and a drain must work whatever production serves.
        cases += [(action, older, unread, None) for action in ("drain", "catalogue-staging", "catalogue-production")]
        cases = [(*case, {}, {}) for case in cases]
        # What touches production starts only from a production- tag on main; staging alone starts from main.
        same = {"status": "identical"}
        def settings(environment, *policies):
            return {f"{base}/environments/{environment}/deployment-branch-policies": {"branch_policies": list(policies)}}
        for action in ("release", "production", "drain", "catalogue-production"):
            cases += [(action, floor, same, "production- tag only", {"GITHUB_REF": ref}, {})
                      for ref in ("refs/heads/main", "refs/heads/production-x", "refs/tags/v2026.1228.0")]
            cases += [(action, floor, same, "not on main", {}, {f"{base}/compare/{tagged}...main?per_page=1": {"status": "diverged"}}),
                      (action, floor, same, "from production-* tags only", {}, settings("production", main)),
                      (action, floor, same, "from production-* tags only", {}, settings("production", main, tags))]
        cases += [("staging", floor, same, "protected main only", {"GITHUB_REF": production_tag}, {}),
                  ("staging", floor, same, None, {}, settings("staging", main, pulls)),
                  ("release", floor, same, "production-* tags for a release", {}, settings("staging", main, pulls)),
                  ("staging", floor, same, "main, pull requests and production-* tags only", {},
                   settings("staging", main, {"type": "branch", "name": "*"}))]
        for action, sha, answer, reason, changed, answers in cases:
            with self.subTest(action=action, sha=sha, answer=answer, changed=changed, answers=answers), tempfile.TemporaryDirectory() as directory:
                temp = Path(directory)
                (temp / "gh").write_text(stub)
                (temp / "gh").chmod(0o755)
                (temp / "output").touch()
                compared = f"{base}/compare/{floor}...{sha}?per_page=1"
                env = {"PATH": f"{temp}:/usr/bin:/bin", "GITHUB_REPOSITORY": "o/r", "GITHUB_SHA": tagged,
                       "GITHUB_REF": "refs/heads/main" if action in ("staging", "catalogue-staging") else production_tag,
                       "GITHUB_REF_PROTECTED": "true", "GITHUB_RUN_ATTEMPT": "1", "GITHUB_OUTPUT": str(temp / "output"),
                       "SHA": sha, "ACTION": action, "STAGING_INTERACTIONS": "false", "ASKED": str(temp / "asked"),
                       "ANSWERS": json.dumps(green(sha) | {compared: answer} | answers)} | changed
                run = subprocess.run([sys.executable, "-c", guard], env=env, capture_output=True, text=True, timeout=30)
                self.assertEqual(run.returncode, 1 if reason else 0, run.stdout + run.stderr)
                # Every later job checks out this output, so a refusal must leave it unset.
                self.assertEqual(f"sha={sha}\n" in (temp / "output").read_text(), not reason)
                self.assertIn(reason or "", run.stdout)
                if not changed and not answers:
                    self.assertEqual(compared in (temp / "asked").read_text(), action in deploys)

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
        armed, cleanup = cast(list[dict[str, object]], self.workflows["deploy-music-staging.yml"]["jobs"]["qualify"]["steps"][3:5])
        armed_env = cast(dict[str, str], armed["env"])
        cleanup_env = cast(dict[str, str], cleanup["env"])
        armed_run = cast(str, armed["run"])
        cleanup_run = cast(str, cleanup["run"])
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
    if args[1] == "qualify":
        world["app_tokens"] = os.environ.get("STAGING_APP_TOKENS", "").split(",")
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
                env: dict[str, str] = {**dict.fromkeys([*armed_env, *cleanup_env], "synthetic"), "PATH": f"{temp}:/usr/bin:/bin", "TMPDIR": directory,
                       "WORLD": str(state), "GITHUB_SHA": "a" * 40, "GITHUB_RUN_ID": "1", "GITHUB_OUTPUT": str(temp / "output"),
                       "GITHUB_STEP_SUMMARY": str(temp / "summary"), "WRANGLER_OUTPUT_FILE_PATH": str(temp / "wrangler.jsonl"),
                       "MUSIC_BOT_TOKEN_1": "disarmed" if soak else "S1", "MUSIC_BOT_TOKEN_2": "S2", "MUSIC_BOT_TOKEN_3": "S3",
                       "POOL3_RESERVED01_TOKEN": "" if soak else "Reserved01", "MUSIC_GUILD_ID": "100000000000000001",
                       "MUSIC_SMOKE_CHANNEL_ID": rooms[0], "SATURATION_CHANNELS": "" if soak else ",".join(rooms[1:]),
                       "JOINS": "1", "SOAK_SECONDS": soak or "0", "INSTANCE_TYPE": ""}
                def step(script: str) -> subprocess.CompletedProcess[str]:
                    return subprocess.run(["bash", "-e", "-c", script], cwd=temp / "wrangler", env=env, capture_output=True, text=True, timeout=60)
                run = step(armed_run)
                self.assertEqual(run.returncode, 0 if passed else 1, run.stdout + run.stderr)
                ran = cast(dict[str, object], json.loads(state.read_text()))
                checks = cast(list[list[str]], ran["checks"])
                uploads = cast(list[dict[str, object]], ran["uploads"])
                listeners = cast(dict[str, dict[str, object]], ran["listeners"])
                self.assertEqual(checks[0], ["qualify", "--production-holds", "1" if soak else "0"])
                self.assertEqual(ran["app_tokens"], ["S2", "S3"] if soak else ["S1", "S2", "S3", "Reserved01"])
                if world.get("in_voice"):
                    self.assertEqual((uploads, (temp / "output").exists()), ([], False), "nothing is armed, so nothing needs disarming")
                    continue
                self.assertEqual((temp / "output").read_text(), "uploaded=true\n")
                first_secrets = cast(dict[str, str], uploads[0]["secrets"])
                self.assertEqual([first_secrets[f"MUSIC_BOT_TOKEN_{n}"] for n in (1, 2, 3)],
                                 ["S2", "disarmed", "disarmed"] if soak else ["S1", "S2", "disarmed"], "a listener's token never reaches Cloudflare")
                self.assertEqual({name: tuple(listener.values())[:3] for name, listener in listeners.items()},
                                 {"music-listener": ("S3", rooms[0], ids["S2"])} if soak else staffed)
                summary = cast(dict[str, object], json.loads((temp / "summary").read_text().replace("```json", "").replace("```", "")))
                self.assertIs(summary["pass"], passed)
                soak_summary = cast(dict[str, object], summary["soak"]) if soak else {}
                self.assertEqual(soak_summary["seconds"] if soak else summary["listeners_matched"], 1 if soak or not passed else 2)
                disarmed = step(cleanup_run)
                self.assertEqual(disarmed.returncode, 0, disarmed.stderr)
                ran = cast(dict[str, object], json.loads(state.read_text()))
                checks = cast(list[list[str]], ran["checks"])
                uploads = cast(list[dict[str, object]], ran["uploads"])
                second_secrets = cast(dict[str, str], uploads[1]["secrets"])
                self.assertEqual({v for k, v in second_secrets.items() if k.startswith("MUSIC_BOT_TOKEN_")}, {"disarmed"})
                self.assertIn("MUSIC_POOL_SIZE:0", cast(list[str], uploads[1]["args"]))
                self.assertEqual((checks[-1][0], checks[-1][-2:]), ("live", ["--pool", "0"]))

    def test_release_never_cancels_or_drops_a_queued_release(self):
        concurrency = self.workflows["release.yml"]["concurrency"]
        self.assertEqual(concurrency["cancel-in-progress"], "false")
        self.assertEqual(concurrency.get("queue"), "max")

    def test_release_announcement_never_fails_a_published_release(self):
        job = self.workflows["release.yml"]["jobs"]["announce_discord"]
        self.assertEqual(named_step(job, "Announce release on Discord")["continue-on-error"], "true")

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

    def test_music_staging_uploads_and_starts_nothing_before_qualify_accepts_its_tokens(self):
        rooms = {"MUSIC_GUILD_ID": "1" * 18, "MUSIC_SMOKE_CHANNEL_ID": "2" * 18, "ROOM": "3" * 18, "OTHER": "4" * 18}
        qualify = {"MUSIC_BOT_TOKEN_1": "disarmed", "MUSIC_BOT_TOKEN_2": "S2", "MUSIC_BOT_TOKEN_3": "S3", "JOINS": "1",
                   "SOAK_SECONDS": "0", "INSTANCE_TYPE": "", "SATURATION_CHANNELS": ""}
        starts = (
            ("deploy-music-staging.yml", "qualify", 3, qualify, "S2,S3"),
            ("deploy-music-staging.yml", "qualify", 3,
             qualify | {"MUSIC_BOT_TOKEN_1": "S1", "POOL3_RESERVED01_TOKEN": "R1", "SATURATION_CHANNELS": ",".join(digit * 18 for digit in "567")}, "S1,S2,S3,R1"),
            ("music-staging-b3-probe.yml", "probe", 3,
             {"PLAYER_TOKEN": "S2", "LISTENER_TOKEN": "S3", "ADMIN_TOKEN": "R1", "REVISION": "candidate"}, "S2,S3,R1"),
            # The run cannot read the tokens already stored on staging, so it has none to compare.
            ("deploy-music-production.yml", "staging", 6, {"STAGING_INTERACTIONS": "true", "GITHUB_RUN_ATTEMPT": "1"}, ""),
        )
        # Every command that would leave the machine is a stub. Uploads, images and players land in `effects`.
        stub = """#!/bin/bash
        case "${0##*/} $1 $2" in
          "python3 scripts/music-deploy.py qualify") echo "$STAGING_APP_TOKENS" >> "$RUNNER_TEMP/compared"; exit "$REFUSED" ;;
          "python3 ../scripts/ci/music_candidate.py"*) /usr/bin/jq -er --arg name "$2" '.[$name].commit' staging/b3-candidates.json ;;
          "python3 -"*) cat > /dev/null ;;
          python3*|docker*|npx*) echo "${0##*/} $*" >> "$RUNNER_TEMP/effects" ;;
          tar*) mkdir -p "$3/tree/wrangler" ;;
          curl*) cat > /dev/null; echo '{"id": "999999999999999999"}' ;;
          openssl*) echo synthetic-key ;;
        esac
        """
        for workflow, job, step, given, tokens in starts:
            step = self.workflows[workflow]["jobs"][job]["steps"][step]
            for refused in (1, 0):
                with self.subTest(workflow, tokens=tokens, refused=refused), tempfile.TemporaryDirectory() as directory:
                    temp = Path(directory)
                    for name in ("python3", "docker", "npx", "tar", "curl", "openssl", "git", "npm", "sleep"):
                        (temp / name).write_text(stub)
                        (temp / name).chmod(0o755)
                    shutil.copytree(ROOT / "wrangler/staging", temp / "wrangler/staging")
                    (temp / "wrangler/scripts").mkdir()
                    for name in ("scripts/music-deploy.py", "music-followups.wrangler.toml"):
                        (temp / "wrangler" / name).touch()
                    env = {**dict.fromkeys(step["env"], "synthetic"), **rooms, **given, "REFUSED": str(refused), "PATH": f"{temp}:/usr/bin:/bin",
                           "RUNNER_TEMP": str(temp), "TMPDIR": str(temp), "GITHUB_OUTPUT": str(temp / "output"), "SHA": "a" * 40,
                           "GITHUB_SHA": "a" * 40, "GITHUB_RUN_ID": "1"}
                    # An accepted run fails later, at the first answer the stubs do not give. Only what it did before then counts.
                    run = subprocess.run(["bash", "-e", "-c", step["run"]], cwd=temp / "wrangler", env=env, capture_output=True, text=True, timeout=30)
                    self.assertEqual((temp / "compared").read_text(), f"{tokens}\n", run.stderr)
                    self.assertEqual((temp / "effects").exists(), not refused, run.stderr)
                    self.assertTrue(run.returncode or not refused)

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
