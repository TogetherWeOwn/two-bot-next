#!/usr/bin/env python3
"""Offline tests for release candidates: a real git history, a real SSH key and a stand-in GitHub."""

import base64
import contextlib
import copy
from datetime import timedelta
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import release_candidate as rc  # noqa: E402
import release_candidate_fixture as fixture  # noqa: E402

RUN, CI = 900, {"run_id": 77, "attempt": 1}
SETTINGS = {"PRODUCTION_WORKER_URL": "https://production.example.test", "STAGING_WORKER_URL": "https://staging.example.test",
            "TWO_MUSIC_LYRICS_ENABLED": "1"}


class SealedFixture(unittest.TestCase):
    """The same bytes every other reader of the contract tests against."""

    def setUp(self):
        self.archive = (fixture.DIRECTORY / "release-candidate.zip").read_bytes()
        self.expected = json.loads((fixture.DIRECTORY / "expected.json").read_text())

    def read(self, archive=None, run=None, used=False, at=fixture.CREATED):
        return rc.read_candidate(archive or self.archive, run or self.expected["run"], lambda *_: used, rc.moment(at))

    def test_the_committed_bytes_are_what_assemble_seals_today(self):
        for name, data in fixture.build().items():
            self.assertEqual((fixture.DIRECTORY / name).read_bytes(), data, f"run scripts/release_candidate_fixture.py: {name}")

    def test_it_reads_as_the_expected_digest_changes_and_dry_run(self):
        self.assertEqual(self.expected["artifact"]["digest"], f"sha256:{rc.sha256(self.archive)}")
        self.assertEqual(self.read(), self.expected["candidate"])
        self.assertIs(self.read()["approved"], False)

    def test_it_expires_and_a_used_approval_is_never_ready(self):
        for row in self.expected["states"]:
            self.assertEqual(self.read(at=row["at"])["state"], row["state"], row["at"])
        self.assertEqual(self.read(used=True)["state"], "used")

    def test_a_changed_archive_or_another_producer_is_invalid(self):
        raw = fixture.pack(b"{}\n")
        self.assertEqual(self.read(archive=raw)["state"], "invalid")
        self.assertEqual(self.read(archive=b"not a zip")["state"], "invalid")
        for change in ({"path": ".github/workflows/ci.yml"}, {"head_branch": "feature"}, {"run_attempt": 2},
                       {"conclusion": "failure"}, {"event": "push"}, {"head_repository": {"id": 1}}):
            with self.subTest(change):
                self.assertEqual(self.read(run=self.expected["run"] | change)["state"], "invalid")


class World(unittest.TestCase):
    """main is baseline, #1, #2 (the source) and #3, merged after the candidate was cut."""

    @classmethod
    def setUpClass(cls):
        cls.directory = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.directory.cleanup)
        cls.root = Path(cls.directory.name)
        cls.repo = cls.root / "repo"
        cls.repo.mkdir()
        cls.git("init", "-q", "-b", "main")
        cls.shas = [cls.commit(title) for title in ("base (#9)", "fix: one (#1)", "feat: two (#2)", "feat: later (#3)")]
        cls.baseline, cls.first, cls.source, cls.later = cls.shas
        cls.git("update-ref", "refs/remotes/origin/main", cls.later)
        cls.git("switch", "-q", "-c", "side", cls.source)
        cls.side = cls.commit("fix: hot (#4)")
        for name in ("owner", "stranger"):
            subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "", "-f", str(cls.root / name)], check=True)
        cls.approvers = cls.root / "approvers"
        cls.approvers.write_text(f'{rc.PRINCIPAL} namespaces="{rc.NAMESPACE}" {(cls.root / "owner.pub").read_text()}')

    @classmethod
    def git(cls, *args):
        env = os.environ | {"GIT_AUTHOR_NAME": "t", "GIT_AUTHOR_EMAIL": "t@example.test", "GIT_COMMITTER_NAME": "t",
                            "GIT_COMMITTER_EMAIL": "t@example.test", "GIT_CONFIG_GLOBAL": "/dev/null"}
        return subprocess.run(["git", *args], cwd=cls.repo, env=env, check=True, capture_output=True, text=True).stdout.strip()

    @classmethod
    def commit(cls, title):
        cls.git("commit", "-q", "--allow-empty", "-m", title)
        return cls.git("rev-parse", "HEAD")

    def setUp(self):
        patcher = mock.patch.object(rc, "ROOT", self.repo)
        patcher.start()
        self.addCleanup(patcher.stop)
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)

    def draft(self, scopes=("worker", "migrations", "music", "publication"), **changes):
        row = {commit: {"number": number, "title": title, "commit": commit}
               for commit, number, title in ((self.source, 2, "feat: two"), (self.first, 1, "fix: one"))}
        draft = copy.deepcopy(fixture.draft())
        draft["components"] = {scope: draft["components"][scope] | {"baseline": self.baseline, "adds": list(row.values())}
                               for scope in scopes}
        draft["dry_run"] = {"ci": CI, "checks": {scope: list(rc.SCOPE_DRY_RUNS[scope]) for scope in scopes}}
        draft |= {"source_sha": self.source, "settings": rc.current_settings(scopes, SETTINGS), "pipeline_sha256": "a" * 64}
        draft["prepared"]["run_id"] = RUN
        return draft | changes

    def seal(self, draft=None):
        payload = Path(tempfile.mkdtemp(dir=self.tmp.name))
        return fixture.seal(payload, draft or self.draft()), payload

    def sign(self, raw, key="owner", namespace=rc.NAMESPACE):
        done = subprocess.run(["ssh-keygen", "-Y", "sign", "-q", "-f", str(self.root / key), "-n", namespace],
                              input=raw, check=True, capture_output=True)
        return base64.b64encode(done.stdout).decode()

    def admit(self, raw, payload, component="bot", **changes):
        manifest = rc.parse(raw)
        music = manifest["components"].get("music", {})
        facts = {
            "component": component, "digest": rc.sha256(raw), "approval": None, "approvers": self.approvers, "payload": payload,
            "now": rc.moment("2026-12-25T01:00:00Z"), "live": {scope: {"baseline": entry["baseline"]}
                                                               for scope, entry in manifest["components"].items()},
            "run": fixture.producer() | {"id": RUN}, "ci": CI, "claims": 0, "settings": manifest["settings"],
            "pipeline": "a" * 64, "source": manifest["source_sha"], "action": music.get("action", "")} | changes
        if facts["approval"] is None:
            facts["approval"] = self.sign(raw)
        return rc.admit(raw, **facts)

    def refuse(self, reason, raw, payload, *args, **changes):
        with self.assertRaisesRegex(rc.Refused, reason):
            self.admit(raw, payload, *args, **changes)


class Gate(World):
    def test_an_approved_candidate_hands_back_exactly_what_it_names(self):
        raw, payload = self.seal()
        for component in rc.COMPONENTS:
            manifest = self.admit(raw, payload, component)
        outputs = rc.gate_outputs(manifest)
        self.assertEqual((outputs["source_sha"], outputs["worker"], outputs["migrations_pending"]), (self.source, True, True))
        self.assertEqual(outputs["music_baseline"], self.baseline)
        self.assertEqual(outputs["notes_sha256"], rc.sha256((payload / rc.NOTES).read_bytes()))
        self.assertEqual([row["number"] for row in manifest["components"]["worker"]["adds"]], [2, 1], "#3 merged later")

    def test_a_stale_wider_or_changed_approval_is_refused(self):
        raw, payload = self.seal()
        approval = self.sign(raw)
        cases = {
            "named": {"digest": "0" * 64},
            "changed in production": {"live": {"worker": {"baseline": self.first}, "migrations": {"baseline": self.baseline}}},
            "already used": {"claims": 1},
            "expired": {"now": rc.moment(fixture.EXPIRES)},
            "invalid lifetime": {"now": rc.moment(fixture.CREATED) - timedelta(seconds=1)},
            "CI ran again": {"ci": {"run_id": 77, "attempt": 2}},
            "variable changed": {"settings": {}},
            "workflow changed": {"pipeline": "b" * 64},
            "not a successful release-prepare run": {"run": fixture.producer() | {"id": RUN, "conclusion": "failure"}},
        }
        for reason, change in cases.items():
            with self.subTest(reason):
                self.refuse(reason, raw, payload, approval=approval, **change)

    def test_later_merges_and_dropped_or_reordered_pull_requests_are_refused(self):
        later = {"number": 3, "title": "feat: later", "commit": self.later}
        for name, change in {"later merge": lambda rows: rows.insert(0, later), "dropped": lambda rows: rows.pop(),
                             "reordered": lambda rows: rows.reverse()}.items():
            draft = self.draft()
            change(draft["components"]["worker"]["adds"])
            with self.subTest(name):
                self.refuse("pull requests are not the approved ones", *self.seal(draft))

    def test_an_approval_never_reaches_another_component_commit_or_action(self):
        self.refuse("does not cover bot", *self.seal(self.draft(["music"])))
        raw, payload = self.seal(self.draft(["music"]))
        self.refuse("not the approved one", raw, payload, "music", source=self.later)
        self.refuse("not the approved one", raw, payload, "music", action="drain")

    def test_only_the_enrolled_key_over_these_exact_bytes_approves(self):
        raw, payload = self.seal()
        other, _ = self.seal(self.draft(urgency="urgent"))
        for name, approval in {"another key": self.sign(raw, "stranger"), "another manifest": self.sign(other),
                               "another namespace": self.sign(raw, namespace="git"), "the word yes": base64.b64encode(b"approved").decode(),
                               "a GitHub login": "Rick7C2", "nothing": ""}.items():
            with self.subTest(name):
                self.refuse("approval", raw, payload, approval=approval)

    def test_changed_missing_and_extra_payload_files_are_refused(self):
        def swap(payload):
            (payload / "worker/index.js").write_text("other")

        def link(payload):
            (payload / "worker/index.js").unlink()
            (payload / "worker/index.js").symlink_to("/etc/hostname")

        for name, change in {"swapped": swap, "linked": link, "missing": lambda p: (p / rc.NOTES).unlink(),
                             "extra": lambda p: (p / "extra").write_text("")}.items():
            raw, payload = self.seal()
            change(payload)
            with self.subTest(name):
                self.refuse("approved file|missing or extra", raw, payload)

    def test_urgent_takes_the_same_gate_and_must_be_on_main(self):
        raw, payload = self.seal(self.draft(urgency="urgent"))
        self.admit(raw, payload)
        self.refuse("approval", raw, payload, approval="")
        draft = self.draft(["worker"], urgency="urgent", source_sha=self.side)
        draft["components"]["worker"]["adds"].insert(0, {"number": 4, "title": "fix: hot", "commit": self.side})
        self.refuse("not on main", *self.seal(draft))

    def test_the_gate_refuses_a_tag_object_that_names_an_approved_commit(self):
        self.git("tag", "-f", "-a", "-m", "annotated", "gate", self.source)
        self.refuse("not the ID of a known commit", *self.seal(self.draft(["worker"], source_sha=self.git("rev-parse", "gate"))))

    def test_only_a_recovery_can_take_music_back_or_drain_it(self):
        back = self.draft(["music"], source_sha=self.baseline)
        rows = back["components"]["music"].pop("adds")
        back["components"]["music"] |= {"baseline": self.source, "adds": [], "removes": rows, "action": "production"}
        with self.assertRaisesRegex(rc.Refused, "needs kind recovery"):
            self.seal(back)
        raw, payload = self.seal(back | {"kind": "recovery"})
        self.assertEqual(rc.gate_outputs(self.admit(raw, payload, "music"))["music_baseline"], "")
        self.refuse("approval", raw, payload, "music", approval="")
        drain = self.draft(["music"])
        drain["components"]["music"]["action"] = "drain"
        with self.assertRaisesRegex(rc.Refused, "needs kind recovery"):
            self.seal(drain)
        worker = self.draft(["worker"], kind="recovery")
        worker["components"]["worker"]["removes"] = worker["components"]["worker"]["adds"]
        with self.assertRaisesRegex(rc.Refused, "cannot go back"):
            self.seal(worker)

    def test_the_manifest_has_one_form_only(self):
        raw, _ = self.seal()
        manifest = json.loads(raw)
        for name, data in {"spacing": json.dumps(manifest).encode(), "unknown field": rc.canonical(manifest | {"extra": 1}),
                           "repeated key": raw.replace(b'{\n', b'{\n "kind": "recovery",\n', 1),
                           "other repository": rc.canonical(manifest | {"repository_id": 1}), "not JSON": b"{"}.items():
            with self.subTest(name), self.assertRaises(rc.Refused):
                rc.parse(data)


class Command(World):
    """The commands the workflows run, with GitHub, /readyz and the version script answered here."""

    def setUp(self):
        super().setUp()
        self.out = Path(self.tmp.name) / "output"
        self.env = SETTINGS | {
            "GITHUB_REPOSITORY": rc.REPO, "GITHUB_REPOSITORY_ID": str(rc.REPOSITORY_ID), "GITHUB_EVENT_NAME": "workflow_dispatch",
            "GITHUB_REF": "refs/heads/main", "GITHUB_REF_PROTECTED": "true", "GITHUB_RUN_ATTEMPT": "1", "GITHUB_RUN_ID": str(RUN),
            "GITHUB_SHA": "f" * 40, "GITHUB_ACTOR": "Rick7C2", "GITHUB_OUTPUT": str(self.out),
            "GITHUB_STEP_SUMMARY": str(self.out), "PRODUCTION_AUTO_APPROVE": "true",
            "GITHUB_WORKFLOW_REF": f"{rc.REPO}/.github/workflows/deploy-production.yml@refs/heads/main"}

    def call(self, *argv, **env):
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            code = rc.main(list(argv), self.env | env)
        return code, output.getvalue()

    def github(self, path):
        if path.startswith("pulls/"):
            number = int(path.removeprefix("pulls/"))
            commit = {1: self.first, 2: self.source}[number]
            return {"number": number, "title": f"PR {number}", "merged": True, "merge_commit_sha": commit,
                    "base": {"ref": "main", "repo": {"id": rc.REPOSITORY_ID}}}
        if "ci.yml" in path:
            return {"workflow_runs": [{"id": 77, "run_attempt": 1, "run_number": 5, "head_sha": self.source,
                                       "status": "completed", "conclusion": "success"}]}
        raise AssertionError(path)

    def resolve(self, source, scopes="worker", **env):
        real = rc.git
        script = {"DEPLOY_ID": f"2026.12.25.1+{source[:7]}"}
        with (mock.patch.object(rc, "github", self.github), mock.patch.object(rc, "live_revision", return_value=self.baseline),
              mock.patch.object(rc, "script", return_value=script), mock.patch.object(rc, "pipeline_digest", return_value="a" * 64),
              mock.patch.object(rc, "git", lambda *args: "present" if args[0] == "ls-tree" else real(*args))):
            return self.call("resolve", f"--source-sha={source}", f"--scopes={scopes}", "--kind=release", "--urgency=normal",
                             "--risk=r", "--recovery=r", "--music-action=release", "--channel=nightly", "--expires-hours=72",
                             "--out", str(Path(self.tmp.name) / "part"),
                             **{"GITHUB_WORKFLOW_REF": f"{rc.REPO}/{rc.PREPARE}@refs/heads/main"} | env)

    def test_resolve_pins_the_exact_pull_requests_between_production_and_the_source(self):
        code, message = self.resolve(self.source)
        self.assertEqual(code, 0, message)
        draft = json.loads((Path(self.tmp.name) / "part/draft.json").read_text())
        self.assertEqual([row["number"] for row in draft["components"]["worker"]["adds"]], [2, 1])
        self.assertEqual((draft["source_sha"], draft["dry_run"]["ci"]), (self.source, CI))
        self.assertIn(f"source_sha={self.source}\n", self.out.read_text())

    def test_only_the_full_id_of_a_commit_on_main_reaches_the_build_jobs(self):
        self.git("tag", "-f", "-a", "-m", "annotated", "marked", self.source)
        tag, tree = self.git("rev-parse", "marked"), self.git("rev-parse", f"{self.source}^{{tree}}")
        for name, source in {"a tag object of a commit on main": tag, "a tree": tree, "a branch commit": self.side, "an unknown commit": "e" * 40,
                             "a branch": "main", "a tag": "marked", "a pull request": "refs/pull/1/head", "HEAD": "HEAD", "nothing": "",
                             "a short ID": self.source[:12], "upper case": "ABCDEF" * 6 + "ABCD", "an ancestor": f"{self.source}~1",
                             "a second line": f"{self.source}\nworker=true", "a trailing newline": f"{self.source}\n",
                             "an option": "--output=/tmp/x", "a command": f"{self.source}; id"}.items():
            with self.subTest(name):
                code, message = self.resolve(source)
                self.assertEqual(code, 1, message)
                self.assertIn("the source", message)
                self.assertFalse(self.out.exists(), "a refused source must leave every output unset")

    def test_resolve_refuses_a_commit_off_main_a_branch_run_and_a_rerun(self):
        for reason, source, env in (("not on main", self.side, {}), ("protected main", self.source, {"GITHUB_REF": "refs/heads/x"}),
                                    ("reruns", self.source, {"GITHUB_RUN_ATTEMPT": "2"}), ("full commit", "main", {})):
            with self.subTest(reason):
                code, message = self.resolve(source, **env)
                self.assertEqual(code, 1)
                self.assertIn(reason, message)

    def admission(self, **env):
        return self.call("admit", "--component=bot", f"--candidate-run={RUN}", f"--digest={'0' * 64}", "--payload=/nonexistent", **env)

    def test_without_an_enrolled_key_every_admission_refuses_whoever_asks(self):
        root = Path(self.tmp.name)
        (root / rc.APPROVERS).parent.mkdir()
        (root / rc.APPROVERS).write_text("# nobody\n")
        with mock.patch.object(rc, "ROOT", root):
            code, message = self.admission(RELEASE_APPROVAL="approved by Rick")
        self.assertEqual(code, 1)
        self.assertIn("no release approval key is enrolled", message)

    def test_a_rerun_another_event_ref_or_workflow_is_refused_before_anything_is_read(self):
        for change in ({"GITHUB_RUN_ATTEMPT": "2"}, {"GITHUB_EVENT_NAME": "push"}, {"GITHUB_REF": "refs/tags/v1"},
                       {"GITHUB_REF_PROTECTED": "false"}, {"GITHUB_REPOSITORY_ID": "1"},
                       {"GITHUB_WORKFLOW_REF": f"{rc.REPO}/.github/workflows/release.yml@refs/heads/main"}):
            with self.subTest(change), mock.patch.object(rc, "check_enrolled") as enrolled:
                self.assertEqual(self.admission(**change)[0], 1)
                enrolled.assert_not_called()

    def test_only_hardware_keys_in_this_namespace_can_be_enrolled(self):
        path = Path(self.tmp.name) / "approvers"
        key = f'{rc.PRINCIPAL} namespaces="{rc.NAMESPACE}" sk-ssh-ed25519@openssh.com AAAA'
        path.write_text(f"# note\n{key}\n")
        rc.check_enrolled(path)
        for bad in ("", "# only a comment\n", self.approvers.read_text(), key.replace(rc.PRINCIPAL, "*"),
                    key.replace(f'namespaces="{rc.NAMESPACE}"', f'namespaces="{rc.NAMESPACE}",no-touch-required'),
                    f"{key}\n{self.approvers.read_text()}"):
            path.write_text(bad)
            with self.subTest(bad), self.assertRaises(rc.Refused):
                rc.check_enrolled(path)


class Results(World):
    """A release succeeded only when its own job ran and production then reported the approved state."""

    def setUp(self):
        super().setUp()
        self.manifest = rc.parse(self.seal()[0])
        self.good = {"worker": {"sha": self.source}, "migrations": {"cutover": [509], "store": []},
                     "music": {"action": "production", "sha": self.source},
                     "publication": {"tag": "v2026.1225.0-nightly.747", "sha": self.source, "draft": False, "prerelease": True}}
        self.ran = {"bot": {"gate": "success", "migrate_apply": "success", "deploy": "success", "rollback": "skipped"},
                    "music": {"guard": "success", "gate": "success", "staging": "success", "production": "success"},
                    "publication": {"gate": "success", "quality": "success", "test": "success", "production_serves": "skipped",
                                    "release": "success"}}

    def outcome(self, component, results=None, observed=None, manifest=None):
        return rc.outcome(manifest or self.manifest, component, results or self.ran[component],
                          self.good if observed is None else observed)

    def test_acting_and_reading_back_the_approved_state_succeeds(self):
        for component in rc.COMPONENTS:
            self.assertEqual(self.outcome(component)[0], "succeeded", component)

    def test_skipped_work_is_never_a_success(self):
        for component, results in self.ran.items():
            skipped = {name: "success" if name in ("gate", "guard") else "skipped" for name in results}
            with self.subTest(component):
                self.assertEqual(self.outcome(component, skipped)[0], "unverified")
                self.assertEqual(self.outcome(component, {"gate": "success"})[0], "unverified")

    def test_work_that_nobody_read_back_is_unverified_and_a_wrong_answer_failed(self):
        for component in rc.COMPONENTS:
            with self.subTest(component):
                self.assertEqual(self.outcome(component, observed={})[0], "unverified")
                wrong = {scope: state | {"sha": self.later} for scope, state in self.good.items()}
                self.assertEqual(self.outcome(component, observed=wrong)[0], "failed")

    def test_a_failed_job_fails_the_release(self):
        for component, results in self.ran.items():
            for name in results:
                for state in ("failure", "cancelled"):
                    self.assertEqual(self.outcome(component, results | {name: state})[0], "failed", (component, name))

    def test_migrations_report_what_they_applied(self):
        manifest = copy.deepcopy(self.manifest)
        manifest["components"] = {"migrations": manifest["components"]["migrations"]}
        self.assertEqual(self.outcome("bot", manifest=manifest)[0], "succeeded")
        self.assertEqual(self.outcome("bot", observed={"migrations": {"cutover": [], "store": []}}, manifest=manifest)[0], "failed")
        manifest["components"]["migrations"]["pending"] = []
        skipped = self.ran["bot"] | {"migrate_apply": "skipped", "deploy": "skipped"}
        self.assertEqual(self.outcome("bot", skipped, {}, manifest)[0], "no_change")

    def test_a_rollback_counts_only_when_the_baseline_answers(self):
        results = self.ran["bot"] | {"deploy": "failure", "rollback": "success"}
        for seen, expected in (({"sha": self.baseline}, "rolled_back"), ({"sha": self.source}, "failed"), (None, "unverified")):
            overall, scopes = self.outcome("bot", results, self.good | {"worker": seen})
            self.assertEqual((overall, scopes["migrations"]), (expected, "succeeded"))

    def test_the_command_reads_each_component_back_and_keeps_the_evidence(self):
        raw, payload = self.seal()
        release = {"tag_name": "v2026.1225.0-nightly.747", "draft": False, "prerelease": True}
        answers = lambda path: release if path.startswith("releases/") else {"sha": self.source}  # noqa: E731
        outputs = {"bot": ("migrate_apply", {"applied": '{"cutover":[509],"store":[]}'}),
                   "music": ("production", {"served": f"production {self.source}"}), "publication": ("release", {})}
        for component, (job, values) in outputs.items():
            jobs = {name: {"result": result, "outputs": values if name == job else {}} for name, result in self.ran[component].items()}
            out = Path(self.tmp.name) / f"{component}.json"
            with (self.subTest(component), mock.patch.object(rc, "live_revision", return_value=self.source),
                  mock.patch.object(rc, "github", answers), contextlib.redirect_stdout(io.StringIO())):
                code = rc.main(["result", "--component", component, "--digest", rc.sha256(raw), "--payload", str(payload), "--out", str(out)],
                               {"JOBS": json.dumps(jobs), "GITHUB_RUN_ID": "1"})
                self.assertEqual(code, 0)
                self.assertEqual(json.loads(out.read_text())["outcome"], "succeeded")


if __name__ == "__main__":
    unittest.main()
