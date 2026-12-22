#!/usr/bin/env python3
"""Rehearse music-player-exit.py against a model of staging, with a fault at every call it makes. No network."""

import contextlib
import fcntl
import importlib.util
import io
import json
import os
import re
import signal
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock
from urllib.parse import parse_qs, urlsplit

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("music_player_exit", HERE / "music-player-exit.py")
tool = importlib.util.module_from_spec(spec)
spec.loader.exec_module(tool)

SAVED, READER, OTHER = (f"{n}0000000-0000-4000-8000-000000000000" for n in (1, 2, 3))
PLAYER, NAMESPACE, FIRST = "a" * 64, "b" * 32, "d0000000-0000-4000-8000-000000000000"
EXITED = {"exited": True, "slot": 1, "read_at": "2026-12-22T12:00:00.000Z"}


def idle(workflow, count):
    """A workflow's finished runs, newest first as GitHub lists them."""
    return [{"id": 1000 * workflow + n, "workflow_id": workflow, "run_attempt": 1, "status": "completed"} for n in range(count, 0, -1)]


class Killed(BaseException):
    """The operator's process is gone: no handler runs and nothing it calls answers."""


class Staging:
    """What Cloudflare and GitHub answer. `fault` happens at call number `at`."""

    def __init__(self, at=None, fault=None, verdict=EXITED, pools=None, stored=(PLAYER,)):
        self.at, self.fault, self.verdict, self.stored = at, fault, verdict, stored
        self.pools = {SAVED: "0", OTHER: "1"} | (pools or {})
        self.workflows = {name: {"id": n, "path": f".github/workflows/{name}", "state": "disabled_manually", "updated_at": "2026-12-22T10:00:00Z"}
                          for n, name in enumerate(tool.UPLOADERS, 1)}
        self.runs = {name: idle(workflow["id"], 3) for name, workflow in self.workflows.items()}
        self.tamper = lambda name, page, answer: answer
        self.deployed, self.messages = [(FIRST, SAVED)], [""]
        self.calls, self.landing = [], []
        self.meanwhile = {}

    @property
    def serving(self):
        return self.deployed[-1][1]

    def deploy(self, version, message=""):
        self.deployed.append((f"d{len(self.deployed)}", version))
        self.messages.append(message)

    def land(self):
        while self.landing:
            self.deploy(*self.landing.pop())

    def sleep(self, _):
        if self.fault != "lands after the run":
            self.land()

    def run(self, step, *command, timeout, stdin="", env=None, hold=()):
        n, self.calls = len(self.calls), [*self.calls, step]
        self.meanwhile.pop(step, lambda: None)()
        hit = self.at is not None and (n >= self.at if self.fault in ("killed", "down") else n == self.at)
        cut_off = None
        if "deploy" in command:
            cut_off = command[command.index("deploy") + 1].removesuffix("@100%"), command[command.index("--message") + 1]
            with open(self.journal) as other, self.case.assertRaises(BlockingIOError, msg="a deploy must hold the journal's lock"):
                self.case.assertEqual(os.fstat(hold[0]).st_ino, os.fstat(other.fileno()).st_ino)
                fcntl.flock(other, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if hit and self.fault == "killed":
            # What it started goes on without it.
            self.landing += [cut_off] if cut_off else []
            raise Killed
        if hit and self.fault in ("fails", "down"):
            raise tool.Refused(f"{step} failed")
        if hit and self.fault == "intruder":
            self.deploy(OTHER)
        if hit and self.fault == "refused":
            if env:
                Path(env["WRANGLER_OUTPUT_FILE_PATH"]).write_text(json.dumps({"type": "command-failed", "code": 10000}) + "\n")
            raise tool.Refused(f"{step} failed")
        if hit and self.fault in ("lands later", "lands after the run") and cut_off:
            self.landing.append(cut_off)
            raise tool.Refused(f"{step} timed out")
        out = self.answer(command, stdin, env)
        if hit and self.fault in ("answer lost", "lands later", "lands after the run"):
            raise tool.Refused(f"{step} timed out")
        return out if isinstance(out, str) else json.dumps(out)

    def answer(self, command, stdin, env):
        match command:
            case ("gh", "api", path):
                url = urlsplit(path)
                name, query = url.path.split("/")[5], parse_qs(url.query)
                if not url.path.endswith("/runs"):
                    return self.tamper(name, 0, dict(self.workflows[name]))
                page, size = int(query.get("page", ["1"])[0]), int(query["per_page"][0])
                rows = self.runs[name][(page - 1) * size:page * size]
                return self.tamper(name, page, {"total_count": len(self.runs[name]), "workflow_runs": [dict(row) for row in rows]})
            case ("node", "staging/player-exit-read.mjs"):
                asked = json.loads(stdin)
                said = self.verdict if asked["version"] == self.serving else {"exited": False, "reason": "wrong version"}
                return "a line from Wrangler\n" + (said if isinstance(said, str) else json.dumps(said)) + "\n"
            case ("npx", "--no-install", "wrangler", group, action, *rest):
                if (group, action) == ("deployments", "status"):
                    current, version = self.deployed[-1]
                    return {"id": current, "versions": [{"version_id": version, "percentage": 100}]}
                if (group, action) == ("deployments", "list"):
                    return [{"id": one, "created_on": f"{n:03}", "versions": [{"version_id": version}], "annotations": {"workers/message": message}}
                            for n, ((one, version), message) in enumerate(zip(self.deployed, self.messages))][-10:]
                if (group, action) == ("versions", "view"):
                    return {"id": rest[0], "resources": {"bindings": [
                        {"name": "MUSIC_POOL_SIZE", "type": "plain_text", "text": self.pools[rest[0]]},
                        {"name": "MUSIC_BOT", "type": "durable_object_namespace", "class_name": "MusicBot", "namespace_id": NAMESPACE}]}}
                if (group, action) == ("versions", "upload"):
                    self.pools.setdefault(READER, "0")
                    Path(env["WRANGLER_OUTPUT_FILE_PATH"]).write_text(json.dumps({"type": "version-upload", "version_id": READER}) + "\n")
                    return ""
                if (group, action) == ("versions", "deploy"):
                    self.deploy(rest[0].removesuffix("@100%"), rest[rest.index("--message") + 1])
                    return ""
        raise AssertionError(command)


class PlayerExitTest(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.journal = Path(scratch.name) / "journal.json"

    def operate(self, staging, action="read", blocked=None, **env):
        """
        Run the script's own main. Returns its exit code and output; None as the code when the process was killed. The block
        on `read` is lifted, so that the rest stays rehearsed.
        """
        rows = {"success": True, "errors": [], "result": [{"id": one, "hasStoredData": True} for one in staging.stored], "result_info": {}}

        def objects(_):
            response = io.BytesIO(json.dumps(rows).encode())
            response.status = 200
            return response

        staging.case, staging.journal = self, self.journal
        output = io.StringIO()
        known = {"PLAYER": PLAYER, "SAVED_VERSION": SAVED, "CLOUDFLARE_ACCOUNT_ID": "c" * 32, "CLOUDFLARE_API_TOKEN": "t" * 40}
        with mock.patch.dict("os.environ", known | env), mock.patch.object(tool, "run", staging.run), mock.patch.object(tool, "BLOCKED", blocked), \
                mock.patch.object(tool.music, "_open", objects), mock.patch.object(tool.time, "sleep", staging.sleep), \
                mock.patch.object(tool.signal, "signal"), contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
            try:
                code = tool.main([action, "--journal", str(self.journal)])
            except Killed:
                code = None
        for private in (PLAYER, SAVED, READER, OTHER, NAMESPACE, FIRST, "c" * 32, "t" * 40):
            self.assertNotIn(private, output.getvalue())
        return code, output.getvalue()

    def test_the_script_as_shipped_refuses_to_read_before_any_call_and_can_still_restore(self):
        staging = Staging()
        code, output = self.operate(staging, blocked=tool.BLOCKED)
        self.assertEqual((code, staging.calls, staging.deployed), (1, [], [(FIRST, SAVED)]))
        self.assertIn("can lose the player's alarm", output)
        self.assertFalse(self.journal.exists())
        killed = Staging(self.calls().index("reading the player"), "killed")
        self.assertEqual((self.operate(killed)[0], killed.serving), (None, READER))
        killed.at = None
        self.assertEqual((self.operate(killed, "restore", blocked=tool.BLOCKED)[0], killed.serving), (0, SAVED))

    def test_a_read_serves_only_the_reader_and_restores_the_saved_version(self):
        for verdict, code in ((EXITED, 0), *(({"exited": False, "reason": reason}, 1) for reason in ("wrong player", "invalid", "running", "unavailable"))):
            staging = Staging(verdict=verdict)
            got, output = self.operate(staging)
            self.assertEqual((got, json.loads(output.splitlines()[0])), (code, verdict))
            self.assertEqual([version for _, version in staging.deployed], [SAVED, READER, SAVED])
            self.assertFalse(self.journal.exists())

    def test_nothing_is_uploaded_unless_staging_is_exclusive_saved_and_drained(self):
        for name, staging, env in (
                ("another version serves", Staging(pools={OTHER: "0"}), {"SAVED_VERSION": OTHER}),
                ("the saved version is armed", Staging(pools={SAVED: "1"}), {}),
                ("the player is not stored", Staging(stored=("e" * 64,)), {}),
                ("no player is stored", Staging(stored=()), {})):
            with self.subTest(name):
                self.assertEqual(self.operate(staging, **env)[0], 1)
                self.assertNotIn("uploading the reader", staging.calls)
                self.assertEqual(staging.deployed, [(FIRST, SAVED)])
                self.assertFalse(self.journal.exists())

    def refuses(self, staging, served=(SAVED,)):
        code, output = self.operate(staging)
        self.assertEqual((code, [version for _, version in staging.deployed]), (1, list(served)), output)
        self.assertFalse(self.journal.exists())
        return output

    def test_a_workflow_that_is_on_or_has_an_unfinished_run_on_any_page_stops_the_upload(self):
        for name in tool.UPLOADERS:
            for state in ("active", "disabled_inactivity", "disabled_fork", "deleted"):
                staging = Staging()
                staging.workflows[name]["state"] = state
                self.refuses(staging)
                self.assertNotIn("uploading the reader", staging.calls)
            for status in ("queued", "in_progress", "waiting", "pending", "requested", "action_required"):
                for count, position in ((1, 0), (100, 99), (101, 100), (250, 137), (250, 249)):
                    with self.subTest(name, status=status, count=count, position=position):
                        staging = Staging()
                        staging.runs[name] = idle(staging.workflows[name]["id"], count)
                        staging.runs[name][position]["status"] = status
                        self.assertIn("not finished", self.refuses(staging))
                        self.assertNotIn("uploading the reader", staging.calls)

    def test_a_complete_idle_history_of_any_length_is_allowed(self):
        for count in (0, 1, 99, 100, 101, 200, 250):
            with self.subTest(count=count):
                staging = Staging()
                staging.runs = {name: idle(workflow["id"], count) for name, workflow in staging.workflows.items()}
                self.assertEqual(self.operate(staging)[0], 0)

    def test_an_incomplete_or_malformed_answer_about_a_workflow_stops_the_upload(self):
        def change(at, **fields):
            return lambda page, answer: {**answer, **fields} if page == at else answer

        def row(at, **fields):
            return lambda page, answer: {**answer, "workflow_runs": [{**answer["workflow_runs"][0], **fields}, *answer["workflow_runs"][1:]]} if page == at else answer

        def without(at, field):
            return lambda page, answer: {key: value for key, value in answer.items() if key != field} if page == at else answer

        def fails(page, answer):
            if page == 2:
                raise tool.Refused("reading a Music workflow failed")
            return answer

        def short(page, answer):
            return {"total_count": 99, "workflow_runs": answer["workflow_runs"][:99]} if page == 1 else answer

        def repeated(page, answer):
            rows = answer.get("workflow_runs", [])
            return {**answer, "total_count": 149, "workflow_runs": [*rows[:-1], rows[0]] if page == 2 else rows} if page else answer

        answers = {
            "a short page hides the next one": short, "a repeated run hides another one": repeated,
            "the second page is empty": change(2, workflow_runs=[]), "the second page fails": fails, "the second page is not JSON": lambda page, answer: "<html>" if page == 2 else answer,
            "the second page is a list": lambda page, answer: [answer] if page == 2 else answer,
            "the count is too low": change(1, total_count=100), "the count is zero": lambda page, answer: {**answer, "total_count": 0} if page else answer,
            "the count grows between pages": change(2, total_count=151), "the count shrinks between pages": change(2, total_count=149),
            **{f"the count is {bad!r}": change(1, total_count=bad) for bad in ("150", None, True, -1, 150.0)}, "there is no count": without(1, "total_count"),
            "there are no runs": without(1, "workflow_runs"), **{f"the runs are {bad!r}": change(1, workflow_runs=bad) for bad in (None, {}, "", [None], ["completed"])},
            **{f"a status is {bad!r}": row(1, status=bad) for bad in (None, "", 1, "Completed", "success")},
            **{f"a run ID is {bad!r}": row(1, id=bad) for bad in (None, "1150", True)}, "an attempt is missing": row(1, run_attempt=None),
            "a run belongs to another workflow": row(2, workflow_id=9),
            "the workflow is another one": change(0, path=".github/workflows/ci.yml"), "the workflow has no ID": without(0, "id"), "the workflow has no state": without(0, "state"),
        }
        for name in tool.UPLOADERS:
            for what, answer in answers.items():
                with self.subTest(name, what=what):
                    staging = Staging()
                    staging.runs[name] = idle(staging.workflows[name]["id"], 150)
                    staging.tamper = lambda asked, page, said: answer(page, said) if asked == name else said
                    self.assertNotIn("unexpected", self.refuses(staging))
                    self.assertNotIn("uploading the reader", staging.calls)

    def test_a_workflow_that_changes_after_the_first_check_stops_the_reader_from_serving(self):
        def ran(staging, name):
            staging.runs[name].insert(0, {**staging.runs[name][0], "id": 9999})

        def reran(staging, name):
            staging.runs[name][120]["run_attempt"] = 2

        def runs(staging, name):
            staging.runs[name][120]["status"] = "in_progress"

        def deleted(staging, name):
            del staging.runs[name][120]

        def on(staging, name):
            staging.workflows[name]["state"] = "active"

        def switched_on_and_off(staging, name):
            staging.workflows[name]["updated_at"] = "2026-12-22T10:05:00Z"

        for name in tool.UPLOADERS:
            for change in (ran, reran, runs, deleted, on, switched_on_and_off):
                with self.subTest(name, change=change.__name__):
                    staging = Staging()
                    staging.runs[name] = idle(staging.workflows[name]["id"], 150)
                    staging.meanwhile["uploading the reader"] = lambda: change(staging, name)
                    self.refuses(staging)
                    self.assertIn("uploading the reader", staging.calls)

    def test_inputs_that_are_not_ids_are_refused_before_any_call(self):
        for env in ({"PLAYER": "slot 1"}, {"PLAYER": ""}, {"SAVED_VERSION": "latest"}, {"SAVED_VERSION": ""}):
            staging = Staging()
            self.assertEqual((self.operate(staging, **env)[0], staging.calls), (1, []))
            self.assertFalse(self.journal.exists())

    def test_an_armed_reader_is_never_served(self):
        staging = Staging(pools={READER: "1"})
        self.assertEqual(self.operate(staging)[0], 1)
        self.assertEqual(staging.deployed, [(FIRST, SAVED)])

    def test_an_unusable_verdict_is_refused_and_staging_restored(self):
        for verdict in ("", "exited", "[]", {**EXITED, "slot": True}, {**EXITED, "slot": 4}, {**EXITED, "slot": "1"}, {**EXITED, "exited": 1},
                        {**EXITED, "read_at": PLAYER}, {"exited": False, "reason": PLAYER}, {"exited": False}):
            staging = Staging(verdict=verdict)
            self.assertEqual(self.operate(staging)[0], 1, verdict)
            self.assertEqual(staging.serving, SAVED)

    def test_one_fault_at_any_call_still_restores_the_saved_version(self):
        for fault in ("refused", "answer lost", "lands later"):
            for at in range(len(self.calls())):
                with self.subTest(fault=fault, at=at):
                    staging = Staging(at, fault)
                    code, output = self.operate(staging)
                    self.assertIn(code, (0, 1), output)
                    self.assertEqual((staging.serving, staging.landing), (SAVED, []))
                    self.assertFalse(self.journal.exists())

    def test_a_deploy_that_was_cut_off_is_never_called_restored_before_it_has_landed(self):
        for at in self.deploys():
            with self.subTest(at=at):
                staging = Staging(at, "lands after the run")
                code, output = self.operate(staging)
                self.assertEqual(code, 3)
                self.assertIn("can still land", output)
                self.assertEqual(self.operate(staging, "restore")[0], 3, "it still has not landed")
                staging.land()
                self.assertEqual(self.operate(staging, "restore")[0], 0)
                self.assertEqual(staging.serving, SAVED)
                self.assertFalse(self.journal.exists())

    def test_a_deploy_without_an_answer_is_not_taken_for_a_refusal(self):
        for at in self.deploys():
            staging = Staging(at, "fails")
            code, output = self.operate(staging)
            self.assertEqual((code, staging.serving), (3, SAVED))
            self.assertIn("can still land", output)
            self.journal.unlink()

    def test_a_second_read_cannot_take_over_the_journal(self):
        for step in ("uploading the reader", "deploying a staging version", "reading the player"):
            with self.subTest(step):
                staging, second = Staging(), []
                staging.meanwhile[step] = lambda: second.append(self.operate(staging))
                self.assertEqual(self.operate(staging)[0], 0)
                self.assertEqual([version for _, version in staging.deployed], [SAVED, READER, SAVED])
                self.assertEqual([code for code, _ in second], [3])
        staging = Staging()
        staging.meanwhile["reading a staging version"] = lambda: self.journal.write_text("the other run's")
        self.assertEqual(self.operate(staging)[0], 3)
        self.assertNotIn("uploading the reader", staging.calls)
        self.assertEqual(self.journal.read_text(), "the other run's")

    def test_a_killed_run_or_a_lost_connection_is_finished_by_the_restore_action(self):
        for fault in ("killed", "down"):
            for at in range(len(self.calls())):
                if fault == "down" and at in self.deploys():
                    continue  # a deploy without an answer, which has its own test
                with self.subTest(fault=fault, at=at):
                    staging = Staging(at, fault)
                    code, output = self.operate(staging)
                    self.assertNotIn(code, (0,))
                    if not self.journal.exists():
                        self.assertEqual(staging.deployed, [(FIRST, SAVED)])
                        continue
                    self.assertIn(code, (None, 3), output)
                    self.assertEqual(self.operate(Staging(), "read")[0], 3, "a second read waits for the first")
                    staging.at = None
                    with open(self.journal) as running:
                        fcntl.flock(running, fcntl.LOCK_EX)
                        before = len(staging.calls)
                        self.assertEqual((self.operate(staging, "restore")[0], len(staging.calls)), (3, before))
                    self.assertEqual(self.operate(staging, "restore")[0], 0)
                    self.assertEqual(staging.serving, SAVED)
                    self.assertFalse(self.journal.exists())

    def test_a_version_of_someone_else_is_left_alone_or_its_loss_is_reported(self):
        calls = self.calls()
        deploys = self.deploys()
        for at in range(len(calls)):
            with self.subTest(at=at, step=calls[at]):
                self.journal.unlink(missing_ok=True)
                staging = Staging(at, "intruder")
                code, output = self.operate(staging)
                self.assertNotIn("exited", output)
                if at in deploys:
                    self.assertEqual((code, staging.serving), (3, SAVED))
                    self.assertIn("may have been overwritten", output)
                else:
                    self.assertEqual(staging.serving, OTHER)
                    self.assertIn(code, (1, 3))
                    self.assertRegex(output, "left alone|may have been overwritten|does not serve the saved version")

    def test_restoration_is_not_claimed_while_the_saved_version_reads_armed(self):
        staging = Staging()
        answer = staging.answer

        def armed(command, stdin, env):
            if command[0] == "node":
                staging.pools[SAVED] = "1"
            return answer(command, stdin, env)

        staging.answer = armed
        self.assertEqual(self.operate(staging)[0], 3)
        self.assertTrue(self.journal.exists())

    def test_restore_without_a_usable_journal_changes_nothing(self):
        staging = Staging()
        self.assertEqual(self.operate(staging, "restore")[0], 1)
        self.journal.write_text("{")
        self.assertEqual(self.operate(staging, "restore")[0], 3)
        self.assertEqual(staging.calls, [])

    def calls(self):
        staging = Staging()
        self.assertEqual(self.operate(staging)[0], 0)
        return staging.calls

    def deploys(self):
        return [at for at, step in enumerate(self.calls()) if step == "deploying a staging version"]

    def test_a_command_that_times_out_leaves_no_process_behind(self):
        note = self.journal.with_name("pid")
        with self.assertRaisesRegex(tool.Refused, "^waiting timed out$"):
            tool.run("waiting", "sh", "-c", f"sleep 60 & echo $! > {note}; wait", timeout=1)
        gone = False
        for _ in range(50):
            try:
                gone = Path(f"/proc/{int(note.read_text())}/stat").read_text().split()[2] == "Z"
            except (FileNotFoundError, ProcessLookupError):
                gone = True
            if gone:
                break
            time.sleep(0.1)
        self.assertTrue(gone)

    def test_every_workflow_that_can_upload_staging_music_must_be_off(self):
        uploads = re.compile(r"music\.wrangler\.toml|two-music-staging|deploy-music-(production|staging)\.yml")
        workflows = HERE.parents[1] / ".github/workflows"
        self.assertEqual(sorted(one.name for one in workflows.iterdir() if uploads.search(one.read_text())), sorted(tool.UPLOADERS))


if __name__ == "__main__":
    unittest.main()
