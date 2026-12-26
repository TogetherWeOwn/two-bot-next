#!/usr/bin/env python3
"""Offline tests for release candidates: a real git history, real SSH signatures and a stand-in GitHub."""

import base64
import contextlib
import copy
from datetime import timedelta
import hashlib
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import release_candidate as rc  # noqa: E402
import release_candidate_fixture as fixture  # noqa: E402
import test_worker_container_rollback as cloudflare  # noqa: E402
import worker_container_rollback as rollback  # noqa: E402

RUN, CI = 900, {"run_id": 77, "attempt": 1}
SETTINGS = {"PRODUCTION_WORKER_URL": "https://production.example.test", "STAGING_WORKER_URL": "https://staging.example.test",
            "TWO_MUSIC_LYRICS_ENABLED": "1"}


def ssh_string(*values):
    return b"".join(len(value).to_bytes(4, "big") + value for value in values)


class SoftKey:
    """A security key made of software, so a test can sign with or without a touch. It also shows that an `sk-` key type
    proves nothing about hardware: ssh-keygen accepts its signatures."""

    def __init__(self, path, curve="ed25519"):
        self.path, self.curve = path, curve
        options = ["ed25519"] if curve == "ed25519" else ["EC", "-pkeyopt", "ec_paramgen_curve:P-256"]
        self.openssl("genpkey", "-algorithm", *options, "-out", str(path))
        der = self.openssl("pkey", "-in", str(path), "-pubout", "-outform", "DER")
        if curve == "ed25519":
            self.type = b"sk-ssh-ed25519@openssh.com"
            self.public = ssh_string(self.type, der[-32:], b"ssh:")
        else:
            self.type = b"sk-ecdsa-sha2-nistp256@openssh.com"
            self.public = ssh_string(self.type, b"nistp256", der[-65:], b"ssh:")

    @staticmethod
    def openssl(*args):
        return subprocess.run(["openssl", *args], check=True, capture_output=True).stdout

    def line(self):
        return f'{rc.PRINCIPAL} namespaces="{rc.NAMESPACE}" {self.type.decode()} {base64.b64encode(self.public).decode()}\n'

    def sign(self, raw, namespace=rc.NAMESPACE, flags=1, claimed=None):
        """An SSHSIG as OpenSSH's PROTOCOL.sshsig and PROTOCOL.u2f lay it out. `claimed` writes other flags than the signed ones."""
        inner = b"SSHSIG" + ssh_string(namespace.encode(), b"", b"sha512", hashlib.sha512(raw).digest())
        counter = (7).to_bytes(4, "big")
        data = self.path.with_suffix(".data")
        data.write_bytes(hashlib.sha256(b"ssh:").digest() + bytes([flags]) + counter + hashlib.sha256(inner).digest())
        if self.curve == "ed25519":
            signature = self.openssl("pkeyutl", "-sign", "-rawin", "-inkey", str(self.path), "-in", str(data))
        else:
            der = self.openssl("dgst", "-sha256", "-sign", str(self.path), str(data))
            r_end = 4 + der[3]
            signature = ssh_string(der[4:r_end], der[r_end + 2:])  # DER integers are SSH integers
        flagged = ssh_string(self.type, signature) + bytes([flags if claimed is None else claimed]) + counter
        return self.armor(b"SSHSIG\0\0\0\1" + ssh_string(self.public, namespace.encode(), b"", b"sha512", flagged))

    @staticmethod
    def armor(blob):
        text = b"-----BEGIN SSH SIGNATURE-----\n" + base64.encodebytes(blob) + b"-----END SSH SIGNATURE-----\n"
        return base64.b64encode(text).decode()


class SealedFixture(unittest.TestCase):
    """The same bytes every other reader of the contract tests against."""

    def setUp(self):
        self.archive = (fixture.DIRECTORY / "release-candidate.zip").read_bytes()
        self.expected = json.loads((fixture.DIRECTORY / "expected.json").read_text())

    def test_the_drain_fixture_ships_nothing_and_names_the_live_version(self):
        archive = (fixture.DIRECTORY / "music-drain-candidate.zip").read_bytes()
        expected = json.loads((fixture.DIRECTORY / "music-drain-expected.json").read_text())
        row = rc.read_candidate(archive, expected["run"], lambda *_: False, rc.moment(fixture.CREATED))
        self.assertEqual((row, row["state"]), (expected["candidate"], "ready"))
        self.assertEqual(row["changes"], {"music": {"baseline": fixture.MUSIC, "action": "drain", "version": fixture.MUSIC_VERSION,
                                                    "adds": [], "removes": []}})
        self.assertIsNone(row["dry_run"]["ci"])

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
        cls.owner, cls.stranger, cls.second = (SoftKey(cls.root / name, curve) for name, curve in (
            ("owner", "ed25519"), ("stranger", "ed25519"), ("second", "ecdsa")))
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "", "-f", str(cls.root / "plain")], check=True)
        cls.plain = f'{rc.PRINCIPAL} namespaces="{rc.NAMESPACE}" {(cls.root / "plain.pub").read_text().strip()}\n'
        cls.approvers = cls.root / "approvers"
        cls.approvers.write_text(cls.owner.line() + cls.second.line())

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
        draft |= {"source_sha": self.source, "settings": rc.current_settings(draft["components"], SETTINGS), "pipeline_sha256": "a" * 64}
        draft["prepared"]["run_id"] = RUN
        return draft | changes

    def seal(self, draft=None):
        payload = Path(tempfile.mkdtemp(dir=self.tmp.name))
        return fixture.seal(payload, draft or self.draft()), payload

    def drain(self, **changes):
        """A drain of the baseline, a commit from before release candidates existed."""
        draft = copy.deepcopy(fixture.drain_draft())
        draft["components"]["music"]["baseline"] = self.baseline
        draft["prepared"]["run_id"] = RUN
        return draft | {"source_sha": self.baseline, "pipeline_sha256": "a" * 64} | changes

    def drain_facts(self, **changes):
        return {"live": {"music": {"baseline": self.baseline, "baseline_action": "release", "version": fixture.MUSIC_VERSION} | changes},
                "ci": None}

    def admit(self, raw, payload, component="bot", **changes):
        manifest = rc.parse(raw)
        music = manifest["components"].get("music", {})
        facts = {
            "component": component, "digest": rc.sha256(raw), "approval": None, "approvers": self.approvers, "payload": payload,
            "now": rc.moment("2026-12-25T01:00:00Z"), "live": {scope: {key: entry[key] for key in ("baseline", "version") if key in entry}
                                                               for scope, entry in manifest["components"].items()},
            "run": fixture.producer() | {"id": RUN}, "ci": CI, "claims": 0, "settings": manifest["settings"],
            "pipeline": "a" * 64, "source": manifest["source_sha"], "action": music.get("action", "")} | changes
        if facts["approval"] is None:
            facts["approval"] = self.owner.sign(raw)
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
        self.assertEqual((outputs["music_baseline"], outputs["music_version"]), (self.baseline, fixture.MUSIC_VERSION))
        self.assertEqual((outputs["worker_baseline"], outputs["worker_version"]), (self.baseline, fixture.WORKER_VERSION))
        self.assertEqual(outputs["notes_sha256"], rc.sha256((payload / rc.NOTES).read_bytes()))
        self.assertEqual([row["number"] for row in manifest["components"]["worker"]["adds"]], [2, 1], "#3 merged later")

    def test_a_stale_wider_or_changed_approval_is_refused(self):
        raw, payload = self.seal()
        approval = self.owner.sign(raw)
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
        for name, approval in {"another key": self.stranger.sign(raw), "another manifest": self.owner.sign(other),
                               "another namespace": self.owner.sign(raw, namespace="git"), "the word yes": base64.b64encode(b"approved").decode(),
                               "a GitHub login": "Rick7C2", "nothing": ""}.items():
            with self.subTest(name):
                self.refuse("approval", raw, payload, approval=approval)

    def test_a_touch_of_either_kind_of_security_key_approves(self):
        raw, payload = self.seal()
        for name, key, flags in (("ed25519", self.owner, 1), ("ecdsa", self.second, 1), ("a touch and a PIN", self.owner, 5)):
            with self.subTest(name):
                self.admit(raw, payload, approval=key.sign(raw, flags=flags))

    def test_a_valid_signature_without_a_touch_is_refused(self):
        raw, payload = self.seal()
        for name, key, flags in (("ed25519", self.owner, 0), ("ecdsa", self.second, 0), ("a PIN alone", self.owner, 4)):
            approval = key.sign(raw, flags=flags)
            path = Path(self.tmp.name) / "signature"
            path.write_bytes(base64.b64decode(approval))
            accepted = subprocess.run(["ssh-keygen", "-Y", "verify", "-f", str(self.approvers), "-I", rc.PRINCIPAL, "-n", rc.NAMESPACE,
                                       "-s", str(path)], input=raw, capture_output=True)
            with self.subTest(name):
                self.assertEqual(accepted.returncode, 0, "ssh-keygen alone accepts it, which is why the gate reads the flag")
                self.refuse("without a touch", raw, payload, approval=approval)
                self.refuse("does not sign", raw, payload, approval=key.sign(raw, flags=flags, claimed=flags | 1))

    def test_a_signature_that_cannot_show_a_touch_is_refused(self):
        raw, payload = self.seal()
        good = self.owner.sign(raw)
        text = base64.b64decode(good)
        blob = base64.b64decode(b"".join(text.splitlines()[1:-1]))
        plain = subprocess.run(["ssh-keygen", "-Y", "sign", "-q", "-f", str(self.root / "plain"), "-n", rc.NAMESPACE],
                               input=raw, check=True, capture_output=True).stdout
        both = Path(self.tmp.name) / "both"
        both.write_text(self.approvers.read_text() + self.plain)
        for name, approval in {"an ordinary key": base64.b64encode(plain).decode(), "a cut signature": SoftKey.armor(blob[:-1]),
                               "bytes after it": SoftKey.armor(blob + b"\1"), "another version": SoftKey.armor(blob[:9] + b"\2" + blob[10:]),
                               "no body": SoftKey.armor(b""), "text before it": base64.b64encode(b"x\n" + text).decode(),
                               "two signatures": base64.b64encode(text + text).decode()}.items():
            with self.subTest(name):
                self.refuse("approval", raw, payload, approval=approval, approvers=both)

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

    def test_a_tag_named_like_the_remote_branch_does_not_put_a_commit_on_main(self):
        self.git("tag", "origin/main", self.side)
        self.addCleanup(self.git, "tag", "-d", "origin/main")
        self.assertEqual(self.git("rev-parse", "origin/main"), self.side, "git prefers the tag")
        self.refuse("not on main", *self.seal(self.draft(["worker"], source_sha=self.side)))
        self.admit(*self.seal())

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
        self.assertEqual(rc.gate_outputs(self.admit(raw, payload, "music"))["music_baseline"], self.source)
        self.refuse("approval", raw, payload, "music", approval="")
        with self.assertRaisesRegex(rc.Refused, "needs kind recovery"):
            self.seal(self.drain(kind="release"))
        worker = self.draft(["worker"], kind="recovery")
        worker["components"]["worker"]["removes"] = worker["components"]["worker"]["adds"]
        with self.assertRaisesRegex(rc.Refused, "cannot go back"):
            self.seal(worker)

    def test_a_drain_of_a_legacy_live_version_needs_no_build_and_no_green_ci(self):
        raw, payload = self.seal(self.drain())
        self.assertEqual([path.name for path in payload.rglob("*") if path.is_file()], ["manifest.json"])
        outputs = rc.gate_outputs(self.admit(raw, payload, "music", **self.drain_facts()))
        self.assertEqual((outputs["source_sha"], outputs["music_version"]), (self.baseline, fixture.MUSIC_VERSION))
        self.assertEqual(outputs["expires"], int(rc.moment(fixture.EXPIRES).timestamp()))

    def test_a_drain_passes_every_other_gate(self):
        raw, payload = self.seal(self.drain())
        for reason, change in {"changed in production": self.drain_facts(version="0" * 8 + fixture.MUSIC_VERSION[8:]), "approval is missing": {"approval": ""},
                               "without a touch": {"approval": self.owner.sign(raw, flags=0)}, "already used": {"claims": 1},
                               "expired": {"now": rc.moment(fixture.EXPIRES)}, "workflow changed": {"pipeline": "b" * 64},
                               "not a successful release-prepare run": {"run": fixture.producer() | {"id": RUN, "conclusion": "failure"}}}.items():
            with self.subTest(reason):
                self.refuse(reason, raw, payload, "music", **self.drain_facts() | change)
        self.refuse("changed in production", raw, payload, "music", **self.drain_facts(baseline=self.source))
        self.refuse("not on main", *self.seal(self.drain(source_sha=self.side, components={
            "music": self.drain()["components"]["music"] | {"baseline": self.side}})), "music", **self.drain_facts(baseline=self.side))

    def test_a_drain_approval_never_ships_and_a_release_approval_never_drains(self):
        raw, payload = self.seal(self.drain())
        for action in ("release", "production"):
            self.refuse("not the approved one", raw, payload, "music", action=action, **self.drain_facts())
        for component in ("bot", "publication"):
            self.refuse("does not cover", raw, payload, component, **self.drain_facts())
        raw, payload = self.seal(self.draft(["music"]))
        self.refuse("not the approved one", raw, payload, "music", action="drain")

    def test_the_drain_exemption_cannot_be_borrowed_by_anything_that_ships(self):
        for scopes in (["worker"], ["migrations"], ["music"], ["publication"]):
            draft = self.draft(scopes)
            draft["dry_run"]["ci"] = None
            with self.subTest(scopes), self.assertRaises(rc.Refused):
                self.seal(draft)
        def music(**changes):
            return {"components": {"music": self.drain()["components"]["music"] | changes}}
        rows = self.draft()["components"]["music"]["adds"]
        beside = {"worker": self.draft(["worker"])["components"]["worker"] | {"version": fixture.MUSIC_VERSION}} | self.drain()["components"]
        for name, change in {"a Worker beside it": {"components": self.draft(["worker"])["components"] | self.drain()["components"]},
                             "a Worker dressed as a drain": {"components": beside},
                             "pull requests": music(adds=rows), "removed pull requests": music(removes=rows), "a CI run": {"dry_run": {"ci": CI, "checks": {}}},
                             "another commit than the live one": {"source_sha": self.source}, "no version": music(version=""),
                             "a variable": {"settings": SETTINGS}, "a release's action": music(action="production")}.items():
            with self.subTest(name), self.assertRaises(rc.Refused):
                self.seal(self.drain(**change))
        raw, payload = self.seal(self.drain())
        (payload / "music").mkdir()
        (payload / "music/index.js").write_text("code")
        self.refuse("extra files", raw, payload, "music", **self.drain_facts())

    def test_everything_that_replaces_something_names_the_version_it_replaces(self):
        for scope in ("worker", "migrations", "music"):
            for version in (None, "", "latest", self.baseline, fixture.WORKER_VERSION.upper().replace("0", "A"), f"{fixture.WORKER_VERSION}\n"):
                draft = self.draft([scope])
                draft["components"][scope]["version"] = version
                if version is None:
                    del draft["components"][scope]["version"]
                with self.subTest(scope, version=version), self.assertRaises(rc.Refused):
                    self.seal(draft)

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
            return {"workflow_runs": [{"id": 77, "run_attempt": 1, "run_number": 5, "head_sha": re.search("head_sha=([0-9a-f]{40})", path)[1],
                                       "status": "completed", "conclusion": "success"}]}
        if path in self.environments():
            return self.environments()[path]
        raise AssertionError(path)

    @staticmethod
    def environments(**changes):
        """GitHub's answers about the environments of the bot's jobs, as the owner has to set them up."""
        good = {"can_admins_bypass": False, "deployment_branch_policy": {"custom_branch_policies": True, "protected_branches": False},
                "protection_rules": [{"type": "branch_policy"}, {"type": "required_reviewers", "reviewers": [{"type": "User"}]}]} | changes
        return {path: answer for name in ("production-release", "production-migrate-apply-release") for path, answer in (
            (f"environments/{name}", good), (f"environments/{name}/deployment-branch-policies", {"branch_policies": [{"name": "main", "type": "branch"}]}))}

    def resolve(self, source, scopes="worker", action="release", kind="release", present="present", github=None, live=None, **env):
        real = rc.git
        script = {"DEPLOY_ID": f"2026.12.25.1+{source[:7]}"}
        with (mock.patch.object(rc, "github", github or self.github), mock.patch.object(rc, "live_revision", return_value=self.baseline if live is None else live),
              self.no_deployment_record(), mock.patch.object(rc, "script", return_value=script), mock.patch.object(rc, "pipeline_digest", return_value="a" * 64),
              mock.patch.object(rc, "git", lambda *args: present if args[0] == "ls-tree" else real(*args))):
            return self.call("resolve", f"--source-sha={source}", f"--scopes={scopes}", f"--kind={kind}", "--urgency=normal",
                             "--risk=r", "--recovery=r", f"--music-action={action}", "--channel=nightly", "--expires-hours=72",
                             "--out", str(Path(self.tmp.name) / "part"),
                             **{"GITHUB_WORKFLOW_REF": f"{rc.REPO}/{rc.PREPARE}@refs/heads/main"} | self.serving() | env)

    @staticmethod
    def no_deployment_record():
        """A record of an earlier success does not say what serves now, so reading one is an error."""
        return mock.patch.object(rc, "newest_success_deployment", create=True, side_effect=AssertionError("a Deployment record was read"))

    FIRST_BUILD, SECOND_BUILD = "aaaaaaaa-2222-4333-8444-555555555555", "bbbbbbbb-2222-4333-8444-555555555555"

    def serving(self, version=FIRST_BUILD, sha=None):
        """What a run's own reads of Cloudflare say that both Workers serve."""
        live = {"sha": sha or self.baseline, "version": version}
        return {"WORKER_LIVE": json.dumps(live), "MUSIC_LIVE": json.dumps(live | {"action": "release"})}

    def candidate(self, source, scopes, **options):
        """A candidate from the real `resolve` and `assemble`."""
        shutil.rmtree(Path(self.tmp.name) / "part", ignore_errors=True)
        code, message = self.resolve(source, scopes, **options)
        self.assertEqual(code, 0, message)
        return self.seal(self.drafted())

    def gate(self, component, raw, payload, answer=None, changed=None, **serving):
        """What the real `admit` says about a signed candidate while production serves `serving`. Empty when it is admitted."""
        (self.repo / rc.APPROVERS).parent.mkdir(exist_ok=True)
        (self.repo / rc.APPROVERS).write_text(self.owner.line())
        self.addCleanup((self.repo / rc.APPROVERS).unlink, missing_ok=True)
        manifest = json.loads(raw)

        def github(path):
            if path in (changed or {}):
                if changed[path] is None:
                    raise rc.Refused(f"GitHub did not answer for {path}")
                return changed[path]
            return {f"actions/runs/{RUN}": fixture.producer() | {"id": RUN}}.get(path) or ({"total_count": 0} if "artifacts" in path else self.github(path))
        with (mock.patch.object(rc, "github", github), mock.patch.object(rc, "pipeline_digest", return_value="a" * 64),
              mock.patch.object(rc, "live_revision", return_value=self.baseline if answer is None else answer), self.no_deployment_record()):
            code, message = self.call(
                "admit", f"--component={component}", f"--candidate-run={RUN}", f"--digest={rc.sha256(raw)}", f"--payload={payload}",
                *([f"--source-sha={manifest['source_sha']}", f"--music-action={manifest['components']['music']['action']}"] if component == "music" else []),
                RELEASE_APPROVAL=self.owner.sign(raw), GITHUB_WORKFLOW_REF=f"{rc.REPO}/.github/workflows/{rc.COMPONENTS[component][0]}@refs/heads/main",
                **self.serving() | serving)
        self.assertEqual(code, 1 if message.startswith("::error::") else 0, message)
        return message if code else ""

    def test_another_promotion_of_the_live_commit_makes_an_unused_candidate_stale(self):
        """Two approved candidates over one live build. The second deploys the commit that is already live, which is a new build of it."""
        for component, scopes, action in (("bot", "worker", "release"), ("bot", "migrations", "release"), ("bot", "worker,migrations", "release"),
                                          ("music", "music", "release"), ("music", "music", "production")):
            with self.subTest(scopes, action=action):
                waiting = self.candidate(self.source, scopes, action=action)
                again = self.candidate(self.baseline, scopes, action=action)
                self.assertNotEqual(waiting[0], again[0])
                self.assertEqual((self.gate(component, *waiting), self.gate(component, *again)), ("", ""), "both fit what they were prepared over")
                for candidate in (waiting, again):
                    self.assertIn("changed in production", self.gate(component, *candidate, **self.serving(self.SECOND_BUILD)))
                self.assertEqual(self.gate(component, *waiting), "", "a rollback to that same version makes it fit again")

    def test_a_missing_or_unprotected_environment_is_refused_before_the_approval_is_used(self):
        """GitHub makes a missing environment without protection when a job names it, so the gate has to look first."""
        created_by_github = {"can_admins_bypass": True, "protection_rules": [], "deployment_branch_policy": None}
        no_reviewer = [{"type": "branch_policy"}, {"type": "required_reviewers", "reviewers": []}]
        for scopes, name in (("worker", "production-release"), ("migrations", "production-migrate-apply-release")):
            candidate, path = self.candidate(self.source, scopes), f"environments/{name}"
            self.assertEqual(self.gate("bot", *candidate, changed={other: None for other in self.environments() if not other.startswith(path)}), "",
                             "an environment that no job of this candidate uses is not asked")
            for reason, changed in (
                    ("is missing or unreadable", {path: None}), ("is missing or unreadable", {f"{path}/deployment-branch-policies": None}),
                    ("needs a required reviewer", {path: created_by_github}),
                    ("needs a required reviewer", {path: self.environments(protection_rules=no_reviewer)[path]}),
                    ("no admin bypass", {path: self.environments(can_admins_bypass=True)[path]}),
                    ("from main only", {path: self.environments(deployment_branch_policy=None)[path]}),
                    ("from main only", {f"{path}/deployment-branch-policies": {"branch_policies": []}}),
                    ("from main only", {f"{path}/deployment-branch-policies": {"branch_policies": [{"name": "main", "type": "tag"}]}})):
                with self.subTest(scopes, reason=reason, changed=changed):
                    message = self.gate("bot", *candidate, changed=changed)
                    self.assertIn(reason, message)
                    self.assertIn(name, message)

    def test_a_change_of_something_else_leaves_an_approval_usable(self):
        other = self.serving(self.SECOND_BUILD, self.first)
        bot, music = self.candidate(self.source, "worker,migrations"), self.candidate(self.source, "music")
        self.assertEqual(self.gate("bot", *bot, MUSIC_LIVE=other["MUSIC_LIVE"]), "", "another Music release")
        self.assertEqual(self.gate("music", *music, WORKER_LIVE=other["WORKER_LIVE"], answer=self.first), "", "another bot release")
        both = self.candidate(self.source, "worker,music")
        self.assertEqual(self.gate("bot", *both, MUSIC_LIVE=other["MUSIC_LIVE"]), "")
        self.assertIn("changed in production", self.gate("music", *both, MUSIC_LIVE=other["MUSIC_LIVE"]))

    def test_a_worker_that_does_not_answer_is_named_by_cloudflare_alone(self):
        """An outage must not stop a Worker release, and it must not loosen what the release replaces."""
        down = self.candidate(self.source, "worker", live="")
        self.assertEqual(self.drafted()["components"]["worker"]["baseline"], self.baseline)
        self.assertEqual(self.gate("bot", *down, answer=""), "")
        self.assertIn("changed in production", self.gate("bot", *down, answer="", **self.serving(self.SECOND_BUILD)))
        self.assertIn("changed in production", self.gate("bot", *down, answer="", **self.serving(sha=self.first)))

    def test_a_missing_or_contradicted_identity_is_refused(self):
        for scopes in ("worker", "migrations", "worker,migrations"):
            candidate = self.candidate(self.source, scopes)
            self.out.unlink()
            for reason, facts in (("was not read from Cloudflare", {"WORKER_LIVE": ""}), ("another commit", {"live": self.first})):
                for answers in ("up", "down") if "live" not in facts else ("up",):
                    with self.subTest(scopes, reason=reason, answers=answers):
                        shutil.rmtree(Path(self.tmp.name) / "part", ignore_errors=True)
                        asked = {"live": self.baseline if answers == "up" else ""} | facts
                        code, message = self.resolve(self.source, scopes, **asked)
                        self.assertEqual((code, self.out.exists()), (1, False), message)
                        self.assertIn(reason, message)
                        serving = {key: value for key, value in facts.items() if key != "live"}
                        self.assertIn(reason, self.gate("bot", *candidate, answer=asked["live"], **serving))

    def test_resolve_pins_the_exact_pull_requests_between_production_and_the_source(self):
        code, message = self.resolve(self.source)
        self.assertEqual(code, 0, message)
        draft = json.loads((Path(self.tmp.name) / "part/draft.json").read_text())
        self.assertEqual([row["number"] for row in draft["components"]["worker"]["adds"]], [2, 1])
        self.assertEqual((draft["source_sha"], draft["dry_run"]["ci"]), (self.source, CI))
        self.assertIn(f"source_sha={self.source}\n", self.out.read_text())

    def test_the_scopes_can_be_typed_with_spaces(self):
        code, message = self.resolve(self.source, "worker, migrations")
        self.assertEqual(code, 0, message)
        self.assertEqual(set(self.drafted()["components"]), {"worker", "migrations"})
        for bad in ("worker, worker", "worker,", "", "worker migrations", "Worker"):
            with self.subTest(bad):
                self.assertIn("scopes are repeated or unknown", self.resolve(self.source, bad)[1])

    def test_migrations_need_the_revision_that_answers_and_not_only_the_one_cloudflare_names(self):
        for scopes in ("migrations", "worker,migrations"):
            candidate = self.candidate(self.source, scopes)
            self.assertEqual({(entry["baseline"], entry["version"]) for entry in self.drafted()["components"].values()}, {(self.baseline, self.FIRST_BUILD)})
            self.assertEqual(self.gate("bot", *candidate), "")
            self.assertIn("live production revision is unreadable", self.gate("bot", *candidate, answer=""))
            self.out.unlink()
            code, message = self.resolve(self.source, scopes, live="")
            self.assertEqual((code, self.out.exists()), (1, False), "nothing is built or planned")
            self.assertIn("live production revision is unreadable", message)

    def drafted(self):
        return json.loads((Path(self.tmp.name) / "part/draft.json").read_text())

    def live(self, **changes):
        return json.dumps({"action": "release", "sha": self.baseline, "version": fixture.MUSIC_VERSION} | changes)

    def test_a_drain_of_a_commit_without_this_tooling_or_green_ci_can_be_prepared(self):
        def no_github(path):
            raise AssertionError(f"a drain asked GitHub for {path}")
        code, message = self.resolve(self.baseline, "music", "drain", "recovery", present="", github=no_github, MUSIC_LIVE=self.live())
        self.assertEqual(code, 0, message)
        payload = Path(self.tmp.name) / "part"
        manifest = rc.parse(rc.assemble(payload))
        self.assertEqual((manifest["files"], manifest["dry_run"]["ci"], manifest["source_sha"]), ({}, None, self.baseline))
        self.assertEqual(manifest["components"]["music"]["version"], fixture.MUSIC_VERSION)
        self.assertIn("music=false\n", self.out.read_text(), "nothing is built")

    def test_only_the_live_version_can_be_drained_and_only_alone(self):
        for reason, source, scopes, kind, live in (
                ("does not serve this commit", self.source, "music", "recovery", self.live()), ("was not read", self.baseline, "music", "recovery", ""),
                ("cannot share", self.baseline, "music,worker", "recovery", self.live()), ("needs kind recovery", self.baseline, "music", "release", self.live())):
            with self.subTest(reason):
                code, message = self.resolve(source, scopes, "drain", kind, present="", MUSIC_LIVE=live)
                self.assertEqual(code, 1)
                self.assertIn(reason, message)
                self.assertFalse(self.out.exists())

    def test_red_or_missing_ci_and_an_old_source_still_stop_everything_that_ships(self):
        red = lambda path: self.github(path) if "ci.yml" not in path else {"workflow_runs": [  # noqa: E731
            {"id": 77, "run_attempt": 2, "run_number": 5, "head_sha": self.source, "status": "completed", "conclusion": "failure"}]}
        for scopes, action, kind in (("worker", "release", "release"), ("music", "release", "release"), ("music", "production", "recovery")):
            with self.subTest(scopes, action=action):
                self.assertIn("is not green", self.resolve(self.source, scopes, action, kind, github=red, MUSIC_LIVE=self.live())[1])
                self.assertIn("predates", self.resolve(self.source, scopes, action, kind, present="", MUSIC_LIVE=self.live())[1])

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

    def test_the_gate_command_admits_a_drain_of_the_live_version_only(self):
        raw, payload = self.seal(self.drain())
        (self.repo / rc.APPROVERS).parent.mkdir(exist_ok=True)
        (self.repo / rc.APPROVERS).write_text(self.owner.line())
        self.addCleanup((self.repo / rc.APPROVERS).unlink)

        def github(path):
            if path == f"actions/runs/{RUN}":
                return fixture.producer() | {"id": RUN}
            self.assertEqual(path, f"actions/artifacts?name=release-claim-music-{rc.sha256(raw)}&per_page=1", "no CI run is asked")
            return {"total_count": 0}
        for live, reason in ((self.live(), None), (self.live(version="0" * 8 + fixture.MUSIC_VERSION[8:]), "changed in production"),
                             (self.live(sha=self.source), "changed in production"), ("", "was not read from Cloudflare")):
            with (self.subTest(live), mock.patch.object(rc, "github", github), mock.patch.object(rc, "pipeline_digest", return_value="a" * 64),
                  mock.patch.object(rc, "datetime", mock.Mock(wraps=rc.datetime, now=lambda _: rc.moment("2026-12-25T01:00:00Z"),
                                                               strptime=rc.datetime.strptime))):
                code, message = self.call(
                    "admit", "--component=music", f"--candidate-run={RUN}", f"--digest={rc.sha256(raw)}", f"--payload={payload}",
                    f"--source-sha={self.baseline}", "--music-action=drain", RELEASE_APPROVAL=self.owner.sign(raw), MUSIC_LIVE=live,
                    GITHUB_WORKFLOW_REF=f"{rc.REPO}/.github/workflows/deploy-music-production.yml@refs/heads/main")
                self.assertEqual((code, reason is None or reason in message), (0 if reason is None else 1, True), message)
        self.assertIn(f"music_version={fixture.MUSIC_VERSION}\n", self.out.read_text())

    def test_a_rerun_another_event_ref_or_workflow_is_refused_before_anything_is_read(self):
        for change in ({"GITHUB_RUN_ATTEMPT": "2"}, {"GITHUB_EVENT_NAME": "push"}, {"GITHUB_REF": "refs/tags/v1"},
                       {"GITHUB_REF_PROTECTED": "false"}, {"GITHUB_REPOSITORY_ID": "1"},
                       {"GITHUB_WORKFLOW_REF": f"{rc.REPO}/.github/workflows/release.yml@refs/heads/main"}):
            with self.subTest(change), mock.patch.object(rc, "check_enrolled") as enrolled:
                self.assertEqual(self.admission(**change)[0], 1)
                enrolled.assert_not_called()

    def test_only_security_key_types_in_this_namespace_can_be_enrolled(self):
        path = Path(self.tmp.name) / "approvers"
        key = f'{rc.PRINCIPAL} namespaces="{rc.NAMESPACE}" sk-ssh-ed25519@openssh.com AAAA'
        path.write_text(f"# note\n{key}\n")
        rc.check_enrolled(path)
        rc.check_enrolled(self.approvers)  # made of software: the type proves no hardware
        for bad in ("", "# only a comment\n", self.plain, key.replace(rc.PRINCIPAL, "*"),
                    key.replace(f'namespaces="{rc.NAMESPACE}"', f'namespaces="{rc.NAMESPACE}",no-touch-required'),
                    f"{key}\n{self.plain}"):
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
                    "music": {"guard": "success", "live": "success", "gate": "success", "staging": "success", "production": "success",
                              "drain": "skipped"},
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
            skipped = {name: "success" if name in ("gate", "guard", "live") else "skipped" for name in results}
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
                if name == "drain":
                    continue  # it never runs in the release that is tested here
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

    def test_a_rollback_counts_only_with_its_proof_and_when_the_baseline_answers(self):
        results = self.ran["bot"] | {"deploy": "failure", "rollback": "success"}
        for proof in ({}, {"rollback": {"sha": self.baseline}}):
            for seen, expected in (({"sha": self.baseline}, "rolled_back"), ({"sha": self.source}, "failed"), (None, "unverified")):
                overall, scopes = self.outcome("bot", results, self.good | {"worker": seen} | proof)
                self.assertEqual((overall, scopes["migrations"]), (expected if proof else "failed", "succeeded"))
        self.assertEqual(self.outcome("bot", results | {"rollback": "failure"}, self.good | {"worker": {"sha": self.baseline}} | proof)[0], "failed")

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
                               {"JOBS": json.dumps(jobs), "GITHUB_RUN_ID": "1", "GITHUB_RUN_ATTEMPT": "1"})
                self.assertEqual(code, 0)
                self.assertEqual(json.loads(out.read_text())["outcome"], "succeeded")

    def test_a_drain_succeeds_through_its_own_job_only(self):
        manifest = rc.parse(self.seal(self.drain())[0])
        ran = self.ran["music"] | {"staging": "skipped", "production": "skipped", "drain": "success"}
        seen = {"music": {"action": "drain", "sha": self.baseline}}
        self.assertEqual(self.outcome("music", ran, seen, manifest)[0], "succeeded")
        self.assertEqual(self.outcome("music", ran, {}, manifest)[0], "unverified")
        self.assertEqual(self.outcome("music", ran | {"drain": "failure"}, seen, manifest)[0], "failed")
        self.assertEqual(self.outcome("music", self.ran["music"], seen, manifest)[0], "unverified")

    def rerun(self, component, needs, first=None, recorded=0, live=None, manifest=None, restored=None, attempt="2"):
        """What the result job of an attempt writes, given its `needs`, attempt 1's jobs, whether attempt 1 left a result and its proof of a restore."""
        raw, payload = self.seal(manifest)
        first = self.ran[component] | (first or {})
        rows = [{"name": rc.JOB_TITLES[name], "conclusion": conclusion} for name, conclusion in first.items()]

        def github(path):
            if path == "actions/runs/5/attempts/1/jobs?per_page=100":
                return {"jobs": rows}
            self.assertEqual(path, f"actions/runs/5/artifacts?name=release-result-{component}-{rc.sha256(raw)}")
            return {"total_count": recorded}
        out, output = Path(self.tmp.name) / "result.json", Path(self.tmp.name) / "output"
        out.unlink(missing_ok=True)
        output.write_text("")
        jobs = {name: {"result": result, "outputs": {}} for name, result in (self.ran[component] | needs).items()}
        with (mock.patch.object(rc, "github", github), mock.patch.object(rc, "live_revision", return_value=live),
              contextlib.redirect_stdout(io.StringIO()) as said):
            code = rc.main(["result", "--component", component, "--digest", rc.sha256(raw), "--payload", str(payload), "--out", str(out),
                            *(["--restored", str(restored)] if restored else [])],
                           {"JOBS": json.dumps(jobs), "GITHUB_RUN_ID": "5", "GITHUB_RUN_ATTEMPT": attempt, "GITHUB_OUTPUT": str(output)})
        self.assertEqual(code, 0, said.getvalue())
        return json.loads(out.read_text())["outcome"] if out.exists() else output.read_text()

    def test_a_rerun_keeps_the_result_that_the_first_attempt_recorded(self):
        for component in ("bot", "music"):
            self.assertEqual(self.rerun(component, {rc.SCOPE_JOBS["music" if component == "music" else "worker"]: "failure"}, recorded=1),
                             "recorded=true\n")

    def test_a_rerun_after_a_failed_report_reports_what_the_first_attempt_did(self):
        refused = {"production": "failure"}  # a rerun of the job itself only refuses
        self.assertEqual(self.rerun("music", {}), "succeeded")
        self.assertEqual(self.rerun("music", refused), "succeeded")
        self.assertEqual(self.rerun("music", refused, first=refused), "failed")
        self.assertEqual(self.rerun("music", {"staging": "failure", "production": "skipped"}), "succeeded")
        self.assertEqual(self.rerun("music", {}, first={"staging": "skipped", "production": "skipped"}), "unverified")
        drained = {"staging": "skipped", "production": "skipped", "drain": "success"}
        self.assertEqual(self.rerun("music", drained | {"drain": "failure"}, first=drained, manifest=self.drain()), "succeeded")

    def test_a_late_look_at_the_worker_never_blames_a_later_release(self):
        worker = self.draft(["worker"])
        ran = {"migrate_apply": "skipped"}
        self.assertEqual(self.rerun("bot", ran, first=ran, live=self.source, manifest=worker), "succeeded")
        self.assertEqual(self.rerun("bot", ran, first=ran, live=self.later, manifest=worker), "unverified")
        back = ran | {"deploy": "failure", "rollback": "success"}
        proof = self.proof()
        self.assertEqual(self.rerun("bot", back, first=back, live=self.baseline, manifest=worker, restored=proof), "rolled_back")
        self.assertEqual(self.rerun("bot", back, first=back, live=self.later, manifest=worker, restored=proof), "unverified")

    def proof(self, sha=None, snapshot=None, evidence=None):
        """What the rollback job keeps after it restored the previous version and image."""
        sha, image = sha or self.baseline, "sha256:" + "a" * 64
        root = Path(tempfile.mkdtemp(dir=self.tmp.name))
        files = {"snapshot/production-rollback-snapshot.json": {
                     "has_previous": True, "worker": "w", "application": "a", "serving_version": fixture.WORKER_VERSION, "serving_sha": sha,
                     "serving_image": f"registry.cloudflare.com/acct/a@{image}"} | (snapshot or {}),
                 "production-auto-rollback-evidence.json": {
                     "variant": "production", "worker": "w", "application": "a", "gate": "stable-200-gateway-ready", "provenance": "validated",
                     "provenance_sha": sha, "restored_version": fixture.WORKER_VERSION, "restored_image_digest": image,
                     "from_version": cloudflare.BAD_VERSION} | (evidence or {})}
        for name, value in files.items():
            (root / name).parent.mkdir(exist_ok=True)
            (root / name).write_text(json.dumps(value))
        return root

    def rollbacks(self, manifest, live, restored=None):
        """The outcome of a failed deploy whose rollback job is green: in its own attempt, and in a rerun where that job only refused."""
        ran = {"migrate_apply": "skipped", "deploy": "failure", "rollback": "success"}
        return {self.rerun("bot", ran, live=live, manifest=manifest, restored=restored, attempt="1"),
                self.rerun("bot", ran | {"rollback": "failure"}, first=ran, live=live, manifest=manifest, restored=restored)}

    def test_a_green_rollback_job_without_proof_is_never_rolled_back(self):
        """Nothing to undo: the job is green and restored nothing. The same commit can also be a different build."""
        worker, again = self.draft(["worker"]), self.draft(["worker"])
        again["components"]["worker"] |= {"baseline": self.source, "adds": []}
        for name, manifest, live in (("the previous commit answers", worker, self.baseline), ("the same commit was built again", again, self.source)):
            with self.subTest(name):
                self.assertEqual(self.rollbacks(manifest, live), {"failed"})
                self.assertEqual(self.rollbacks(manifest, live, Path(self.tmp.name) / "no-artifact"), {"failed"})
                self.assertEqual(self.rollbacks(manifest, live, self.proof(live)), {"rolled_back"})

    def test_a_rollback_whose_snapshot_expired_is_a_failure(self):
        """Its job fails and leaves no proof, whatever production serves by then."""
        ran = {"migrate_apply": "skipped", "deploy": "failure", "rollback": "failure"}
        for live in (self.baseline, self.source, self.later, None):
            with self.subTest(live=live):
                self.assertEqual(self.rerun("bot", ran, live=live, manifest=self.draft(["worker"]), attempt="1"), "failed")

    def test_proof_of_anything_but_the_previous_version_and_image_is_no_proof(self):
        worker = self.draft(["worker"])
        cases = {
            "the failed build's version": {"evidence": {"restored_version": cloudflare.BAD_VERSION}},
            "another image": {"evidence": {"restored_image_digest": "sha256:" + "b" * 64}},
            "another commit": {"evidence": {"provenance_sha": self.source}},
            "not the approved baseline": {"sha": self.first},
            "not the approved version": {"snapshot": {"serving_version": cloudflare.GOOD_VERSION}, "evidence": {"restored_version": cloudflare.GOOD_VERSION}},
            "another Worker": {"evidence": {"worker": "other"}}, "another application": {"evidence": {"application": "other"}},
            "staging": {"evidence": {"variant": "staging"}}, "no stable answer": {"evidence": {"gate": None}},
            "an unproven commit": {"evidence": {"provenance": "legacy-no-sha"}},
            "a stamp that is missing on both sides": {"snapshot": {"serving_sha": None}, "evidence": {"provenance_sha": None}},
            "no version on either side": {"snapshot": {"serving_version": None}, "evidence": {"restored_version": None}},
            "no image on either side": {"snapshot": {"serving_image": "@"}, "evidence": {"restored_image_digest": ""}},
            "no previous version": {"snapshot": {"serving_image": None}},
        }
        for name, change in cases.items():
            with self.subTest(name):
                self.assertEqual(self.rollbacks(worker, self.baseline, self.proof(**change)), {"failed"})
        for name in ("snapshot/production-rollback-snapshot.json", "production-auto-rollback-evidence.json"):
            for text in (None, "", "{", "[]", "null"):
                proof = self.proof()
                (proof / name).unlink() if text is None else (proof / name).write_text(text)
                with self.subTest(name, text=text):
                    self.assertEqual(self.rollbacks(worker, self.baseline, proof), {"failed"})

    def test_the_rollback_script_itself_writes_that_proof(self):
        """The real snapshot and restore against a stand-in Cloudflare. The failed deploy built the same commit again."""
        root, sha = Path(tempfile.mkdtemp(dir=self.tmp.name)), self.source
        (root / "snapshot").mkdir()
        snapshot, evidence = root / "snapshot/production-rollback-snapshot.json", root / "production-auto-rollback-evidence.json"
        common = ["--variant", "production", "--worker", cloudflare.WORKER, "--application", cloudflare.APPLICATION]
        env = {"CLOUDFLARE_ACCOUNT_ID": cloudflare.ACCOUNT, "CLOUDFLARE_API_TOKEN": "token", "OWNERSHIP_CONTROL_TOKEN": "t" * 32}

        def call(serving, *argv):
            routes, state = cloudflare.RollbackRunTests().routes(serving=serving)
            for version in (cloudflare.GOOD_VERSION, cloudflare.BAD_VERSION):
                routes[("GET", f"/workers/scripts/{cloudflare.WORKER}/versions/{version}")] = cloudflare.version_route(version, sha)
            routes |= cloudflare.MainProvenanceTests().snapshot_routes()
            with contextlib.redirect_stdout(io.StringIO()) as said:
                self.assertEqual(rollback.main(list(argv), environ=env, client_factory=lambda *_: cloudflare.FakeClient(routes)), 0, said.getvalue())
            return state
        with (mock.patch.object(cloudflare, "SHA", sha), mock.patch.dict(rollback.Rollback.__init__.__kwdefaults__, sleep=lambda _: None),
              mock.patch.object(rollback, "control_client", return_value=cloudflare.control_stub()[0]),
              mock.patch.object(rollback, "require_ordinary_production_rollback")):
            call(cloudflare.GOOD_VERSION, "snapshot", *common, "--out", str(snapshot))
            state = call(cloudflare.BAD_VERSION, "rollback", *common, "--worker-url", "https://two-bot-next-production.acct.workers.dev",
                         "--snapshot", str(snapshot), "--actor", "a:b", "--evidence", str(evidence))
        self.assertEqual(state.history[0], cloudflare.GOOD_VERSION)
        again = self.draft(["worker"])
        again["components"]["worker"] |= {"baseline": sha, "version": cloudflare.GOOD_VERSION, "adds": []}
        self.assertEqual(self.rollbacks(again, sha, root), {"rolled_back"})
        result = json.loads((Path(self.tmp.name) / "result.json").read_text())
        self.assertEqual(result["observed"]["rollback"], {"sha": sha, "version": cloudflare.GOOD_VERSION, "image": "sha256:" + "a" * 64})


if __name__ == "__main__":
    unittest.main()
