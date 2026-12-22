#!/usr/bin/env python3
"""Read whether the stored staging player exited, then put staging back (docs/staging-music-player-exit.md).

  read     BLOCKED: it refuses before its first call. Serve the reader on staging, ask it, and restore the saved version
  restore  put the saved version back after a read that was cut off

Both need --journal, a private file that names the versions until staging is proven restored. `read` takes PLAYER (the
player's object ID) and SAVED_VERSION (the version that staging must serve before and after) from the environment, with
Cloudflare's staging credentials and an authenticated `gh`. Nothing printed holds an ID. Run from wrangler/.

Exit code 0: the player exited and staging is restored. 1: refused, and staging is unchanged or restored.
3: staging is not proven restored.
"""

from __future__ import annotations

import argparse
import contextlib
import fcntl
import importlib.util
import itertools
import json
import os
import re
import signal
import subprocess
import sys
import tempfile
import time
import uuid
from pathlib import Path

spec = importlib.util.spec_from_file_location("music_deploy", Path(__file__).with_name("music-deploy.py"))
music = importlib.util.module_from_spec(spec)
spec.loader.exec_module(music)
Refused = music.Refused

REPO = "TogetherWeOwn/two-bot-next"
# Every workflow that uploads staging Music, or dispatches one that does.
UPLOADERS = ("deploy-music-auto.yml", "deploy-music-production.yml", "deploy-music-staging.yml", "music-staging-b3-probe.yml")
MESSAGE = "music player exit read"
# Why `read` makes no call. Only a reviewed change that removes the reason may clear it.
BLOCKED = "this reader can lose the player's alarm, and a lost alarm can read as an exit"
SETTLE_SECONDS = 15
RESTORE_LOOKS = 12
SIGNALS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)


class NotRestored(Exception):
    """Staging may not serve the saved version, or something else was served during the run."""


class Journal:
    """
    A private file that says what has to be put back. Only one run can create it. The lock goes to that run and to every
    deploy it started, so a deploy that outlives a killed run keeps `restore` out until it has ended.
    """

    def __init__(self, path: Path, new: bool = False):
        self.path = path
        try:
            self.file = open(os.open(path, os.O_RDWR | os.O_APPEND | (os.O_CREAT | os.O_EXCL if new else 0), 0o600), "r+")
        except FileExistsError:
            raise NotRestored("an earlier read left its journal") from None
        try:
            fcntl.flock(self.file, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            self.file.close()
            raise NotRestored("the read, or a deploy that it started, is still running. Try again when it has ended") from None

    def note(self, **fact: str) -> None:
        self.file.write(json.dumps(fact) + "\n")
        self.file.flush()
        os.fsync(self.file.fileno())

    def facts(self, name: str) -> list[str]:
        self.file.seek(0)
        # Every line but one that a kill cut short. Nothing was done yet on the strength of that one.
        lines = self.file.read().split("\n")[:-1]
        return [fact[name] for fact in map(json.loads, lines) if name in fact]


def run(step: str, *command: str, timeout: int, stdin: str = "", env: dict[str, str] | None = None, hold: tuple[int, ...] = ()) -> str:
    """The command's output. It has its own process group, so none of it outlives a timeout or an interruption."""
    with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True,
                          start_new_session=True, env=os.environ | (env or {}), pass_fds=hold) as child:
        try:
            out, _ = child.communicate(stdin, timeout)
        except subprocess.TimeoutExpired:
            raise Refused(f"{step} timed out") from None
        finally:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(child.pid, signal.SIGKILL)
    if child.returncode:
        raise Refused(f"{step} failed")
    return out


def wrangler(step: str, *args: str, **how) -> str:
    return run(step, "npx", "--no-install", "wrangler", *args, "--config", music.CONFIG, "--env", "staging", timeout=120, **how)


@contextlib.contextmanager
def records():
    """Where Wrangler writes its own records, and a function that reads one kind of them."""
    with tempfile.TemporaryDirectory() as scratch:
        path = Path(scratch) / "wrangler.jsonl"

        def of(kind: str) -> list[dict]:
            try:
                return [one for one in map(json.loads, path.read_text().splitlines()) if one["type"] == kind]
            except (OSError, KeyError, TypeError, ValueError):
                return []

        yield {"WRANGLER_OUTPUT_FILE_PATH": str(path)}, of


def reply(step: str, *args: str):
    try:
        return json.loads(wrangler(step, *args, "--json"))
    except ValueError:
        raise Refused(f"{step} gave no usable answer") from None


def deployment() -> tuple[str, str]:
    """The current deployment's ID and the one version it serves."""
    status = reply("reading the staging deployment", "deployments", "status")
    if not isinstance(status, dict) or not isinstance(status.get("id"), str):
        raise Refused("reading the staging deployment gave no usable answer")
    return status["id"], music.single_version(status)


def drained_version(version_id: str) -> dict:
    version = reply("reading a staging version", "versions", "view", version_id)
    if not isinstance(version, dict) or version.get("id") != version_id:
        raise Refused("Cloudflare returned a different staging version")
    if music.live_pool(version) != 0:
        raise Refused("a staging version does not have MUSIC_POOL_SIZE 0")
    return version


def github(path: str) -> dict:
    try:
        said = json.loads(run("reading a Music workflow", "gh", "api", path, timeout=60))
    except ValueError:
        said = None
    if not isinstance(said, dict):
        raise Refused("reading a Music workflow gave no usable answer")
    return said


def idle_history(name: str) -> tuple:
    """
    A workflow that is switched off, with every run it ever had. The state is read first, so no run can start behind the
    pages. A run that is started again keeps its old place in the list, so an unfinished one can be on any page.
    """
    path = f"repos/{REPO}/actions/workflows/{name}"
    workflow = github(path)
    if type(workflow.get("id")) is not int or workflow.get("path") != f".github/workflows/{name}" or not isinstance(workflow.get("state"), str):
        raise Refused("reading a Music workflow gave no usable answer")
    if workflow["state"] != "disabled_manually":
        raise Refused(f"{name} is not disabled, so it could upload staging during the read")
    runs: dict[int, tuple[int, object]] = {}
    totals = set()
    for page in itertools.count(1):
        said = github(f"{path}/runs?per_page=100&page={page}")
        rows = said.get("workflow_runs")
        if type(said.get("total_count")) is not int or not isinstance(rows, list):
            raise Refused(f"the runs of {name} could not be read completely")
        totals.add(said["total_count"])
        if not rows:
            break
        for one in rows:
            if not isinstance(one, dict) or type(one.get("id")) is not int or type(one.get("run_attempt")) is not int \
                    or one.get("workflow_id") != workflow["id"] or one["id"] in runs:
                raise Refused(f"the runs of {name} could not be read completely")
            runs[one["id"]] = one["run_attempt"], one.get("status")
    # Only the empty page ends the list. Every page has to report exactly the runs that were read.
    if totals != {len(runs)}:
        raise Refused(f"the runs of {name} could not be read completely")
    if any(status != "completed" for _, status in runs.values()):
        raise Refused(f"{name} has a run that is not finished")
    return workflow["id"], workflow.get("updated_at"), runs


def exclusive() -> list[tuple]:
    """A shell is outside the workflows' concurrency group, so none of them may be able to start or still be running."""
    return [idle_history(name) for name in UPLOADERS]


def stored_players(version: dict) -> list[str]:
    rows = music.inventory(f"/workers/durable_objects/namespaces/{music.staging_player_namespace(version)}/objects", "cursor", "cursor", "limit")
    return [row["id"] for row in rows if row.get("hasStoredData") is True and isinstance(row.get("id"), str)]


def upload() -> str:
    """Upload the reader without serving it, so its version ID is on record before anything changes."""
    with records() as (env, of):
        wrangler("uploading the reader", "versions", "upload", "staging/player-exit.ts", "--keep-vars", "--var", f"{music.POOL}:0",
                 "--var", "MUSIC_SMOKE_EXPIRES_AT:0", "--message", MESSAGE, env=env)
        version_id = next((one.get("version_id") for one in of("version-upload")), None)
    if not isinstance(version_id, str) or not music.UUID_ID.fullmatch(version_id):
        raise Refused("uploading the reader gave no version ID")
    return version_id


def serve(version_id: str, journal: Journal) -> None:
    """Deploy under a message of its own, because a deploy that Cloudflare never answered can still land and has to be found."""
    message = f"{MESSAGE} {uuid.uuid4()}"
    journal.note(deploy=message)
    with records() as (env, of):
        try:
            wrangler("deploying a staging version", "versions", "deploy", f"{version_id}@100%", "--yes", "--message", message,
                     env=env, hold=(journal.file.fileno(),))
        except Refused:
            # Only Cloudflare's own error has a number. After a lost connection the deploy may still be under way.
            if any(type(one.get("code")) is int for one in of("command-failed")):
                journal.note(refused=message)
            raise


def ask(player: str, version: str, known: list[str]) -> dict:
    out = run("reading the player", "node", "staging/player-exit-read.mjs", timeout=180,
              stdin=json.dumps({"player": player, "version": version, "known": known}))
    try:
        said = json.loads(out.splitlines()[-1])
        if said["exited"] is True and type(said["slot"]) is int and said["slot"] in (1, 2, 3) and re.fullmatch(r"[0-9T:.Z-]{20,30}", said["read_at"]):
            return {"exited": True, "slot": said["slot"], "read_at": said["read_at"]}
        if said["exited"] is False and re.fullmatch(r"[a-z ]{4,20}", said["reason"]):
            return {"exited": False, "reason": said["reason"]}
    except (IndexError, KeyError, TypeError, ValueError):
        pass
    raise Refused("reading the player gave no usable verdict")


def restore(journal: Journal) -> None:
    """Put the saved version back from whatever staging serves now. Only the reader is ever replaced."""
    for one in SIGNALS:
        signal.signal(one, signal.SIG_IGN)
    try:
        (saved,), (before,), reader = journal.facts("saved"), journal.facts("before"), journal.facts("reader")
    except (OSError, TypeError, ValueError):
        raise NotRestored("the journal cannot be read") from None
    unproven = "staging could not be proven to serve the saved version"
    for _ in range(RESTORE_LOOKS):
        try:
            _, serving = deployment()
            if serving not in (saved, *reader):
                raise NotRestored("staging serves a version that this run did not upload. It was left alone")
            if serving != saved:
                serve(saved, journal)
            else:
                drained_version(saved)
                landed = deployed_since(before, {saved, *reader})
                if set(journal.facts("deploy")) - set(journal.facts("refused")) <= landed:
                    journal.path.unlink()
                    return
                unproven = "a deploy of this run was cut off. It is not in the deployment history, so it can still land"
        except Refused:
            pass
        time.sleep(SETTLE_SECONDS)
    raise NotRestored(unproven)


def deployed_since(before: str, ours: set[str]) -> set[str]:
    """
    The messages of the deployments since this run began. Refuses to go on if one of them served anything else, which a deploy
    of this run may have overwritten between its check and its landing.
    """
    history = reply("reading the staging deployments", "deployments", "list")
    if not isinstance(history, list) or before not in [one.get("id") for one in history]:
        raise Refused("reading the staging deployments gave no usable answer")
    history.sort(key=lambda one: one["created_on"])
    since = history[[one["id"] for one in history].index(before) + 1:]
    if any(version.get("version_id") not in ours for one in since for version in one["versions"]):
        raise NotRestored("another version was served during this run, and may have been overwritten")
    return {(one.get("annotations") or {}).get("workers/message") for one in since}


def read(path: Path) -> dict:
    if BLOCKED:
        raise Refused(f"blocked, because {BLOCKED}")
    player, saved = os.environ.get("PLAYER", ""), os.environ.get("SAVED_VERSION", "")
    if not music.OBJECT_ID.fullmatch(player) or not music.UUID_ID.fullmatch(saved):
        raise Refused("PLAYER must be an object ID and SAVED_VERSION a version ID")
    before, serving = deployment()
    if serving != saved:
        raise Refused("staging does not serve the saved version")
    version = drained_version(saved)
    known = stored_players(version)
    if player not in known:
        raise Refused("Cloudflare does not list this player as stored")
    workflows = exclusive()
    journal = Journal(path, new=True)
    with journal.file:
        journal.note(saved=saved, before=before)
        try:
            reader = upload()
            if music.staging_player_namespace(drained_version(reader)) != music.staging_player_namespace(version):
                raise Refused("the reader is not bound to the saved version's players")
            journal.note(reader=reader)
            if exclusive() != workflows:
                raise Refused("a Music workflow ran or changed since this read began")
            # The last call before serving, because Cloudflare has no conditional deploy.
            if deployment() != (before, saved):
                raise Refused("staging was deployed again since this read began")
            serve(reader, journal)
            return ask(player, reader, known)
        finally:
            restore(journal)


def interrupted(*_) -> None:
    for one in SIGNALS:
        signal.signal(one, signal.SIG_IGN)
    raise Refused("interrupted")


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("action", choices=["read", "restore"])
    parser.add_argument("--journal", type=Path, required=True)
    args = parser.parse_args(argv)
    for one in SIGNALS:
        signal.signal(one, interrupted)
    try:
        if args.action == "restore":
            if not args.journal.exists():
                raise Refused("no journal at that path. A finished read removes it, so check the path")
            journal = Journal(args.journal)
            with journal.file:
                restore(journal)
            print("staging serves the saved version at pool 0")
            return 0
        verdict = read(args.journal)
        print(json.dumps(verdict))
        print("staging serves the saved version at pool 0")
        return 0 if verdict["exited"] else 1
    except NotRestored as error:
        print(f"NOT RESTORED: {error}. Keep every staging upload on hold and follow docs/staging-music-player-exit.md.")
        return 3
    except Exception as error:
        # Another exception's text could hold an ID.
        said = error if isinstance(error, Refused) else f"unexpected {type(error).__name__}"
        if args.journal.exists():
            print(f"NOT RESTORED: {said}. Run the restore action.")
            return 3
        print(f"refused: {said}")
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
