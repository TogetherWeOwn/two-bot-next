#!/usr/bin/env python3
"""Offline tests for music-deploy.py and the committed production music config."""

import contextlib
from datetime import datetime, timedelta, timezone
import email
import hmac
from http.client import BadStatusLine, HTTPResponse, IncompleteRead
import importlib.util
import io
import json
import os
import re
import subprocess
import tempfile
import tomllib
import unittest
import urllib.error
import urllib.request
from unittest import mock
from pathlib import Path

HERE = Path(__file__).parent
spec = importlib.util.spec_from_file_location("music_deploy", HERE / "music-deploy.py")
music = importlib.util.module_from_spec(spec)
spec.loader.exec_module(music)

SHA = "a" * 40
REPO = "TogetherWeOwn/two-bot-next"
VERSION = "11111111-2222-4333-8444-555555555555"
APP = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee"
NS = "b" * 32
S1, S2 = "1" * 64, "2" * 64
APP_PATH = f"/containers/applications/{APP}"
APPLICATIONS = "/containers/applications?per_page=100"
OBJECTS = f"/workers/durable_objects/namespaces/{NS}/objects?limit=100"
INSTANCES = f"{APP_PATH}/instances-v2?per_page=100"
STOP = "2026-01-02T03:04:05Z"


def version(tag=SHA, message="music staging run 42", bindings=()):
    return {"id": "v1", "annotations": {"workers/tag": tag, "workers/message": message},
            "resources": {"bindings": list(bindings)}}


def pool(text, kind="plain_text"):
    return {"name": "MUSIC_POOL_SIZE", "type": kind, "text": text}


def run(**overrides):
    base = {"id": 42, "path": ".github/workflows/deploy-music-production.yml@refs/heads/main",
            "event": "workflow_dispatch", "head_branch": "main", "repository": {"full_name": REPO},
            "head_repository": {"full_name": REPO}, "display_title": f"music staging {SHA}",
            "run_attempt": 1, "status": "completed", "conclusion": "success"}
    return base | overrides


def stage_binding(**overrides):
    return {"name": "MUSIC_BOT", "type": "durable_object_namespace", "class_name": "MusicBot",
            "namespace_id": NS} | overrides


def staging(*bindings):
    return version(bindings=list(bindings) + [stage_binding()]) | {"id": VERSION}


MINUTE_AGO = (datetime.now(timezone.utc) - timedelta(minutes=1)).isoformat(timespec="seconds")


def player(actor, *, state="stopped", stopped=STOP, **overrides):
    return {"id": actor, "application_id": APP, "status": {"state": state, "updated_at": stopped}} | overrides


def envelope(result, **info):
    return {"success": True, "errors": [], "result": result, "result_info": info}


def running(active=0, assigned=0, **overrides):
    """Cloudflare's count of players. The idle spares of a healthy application are not running."""
    counts = {"active": active, "assigned": assigned, "healthy": 3, "stopped": 0, "failed": 0, "scheduling": 0, "starting": 0}
    return envelope({"id": APP, "health": {"errors": [], "instances": counts}} | overrides)


def player_evidence():
    return {APPLICATIONS: envelope([
                {"id": "production", "durable_objects": {"namespace_id": "c" * 32}},
                {"id": APP, "durable_objects": {"namespace_id": NS}},
            ]),
            OBJECTS: envelope([{"id": S1, "hasStoredData": True}, {"id": S2, "hasStoredData": True}]),
            INSTANCES: envelope([player(S1), player(S2)]),
            APP_PATH: running(),
            f"{APP_PATH}/instances/{S1}": envelope(player(S1)),
            f"{APP_PATH}/instances/{S2}": envelope(player(S2))}


def direct(actor):
    return f"{APP_PATH}/instances/{actor}"


def settled(actor, **overrides):
    return player(actor, state="inactive", **overrides)


REPLACED = "the serving version changes before the final read"
STILL_RUNNING = "Cloudflare counts {} running staging music players, and at least one has no instance record"
BAD_COUNT = "count of running staging music players is malformed"
UNRECORDED = {INSTANCES: envelope([]), direct(S1): 404, direct(S2): 404}
# What Cloudflare answers, on top of two stopped players, and what promote must say about it.
# An answer is a JSON envelope, raw bytes, an HTTP error status or a transport error.
HANDOFFS = {
    "both stopped": ({}, None),
    "both reviewed inactive": ({INSTANCES: envelope([settled(S1), settled(S2)]),
                                direct(S1): envelope(settled(S1)), direct(S2): envelope(settled(S2))}, None),
    "one stopped, one reviewed inactive": ({INSTANCES: envelope([player(S1), settled(S2)]),
                                            direct(S2): envelope(settled(S2))}, None),
    "unlisted, but its own record is stopped": ({INSTANCES: envelope([player(S1)])}, None),
    "one stopped, one without a record": ({INSTANCES: envelope([player(S1)]), direct(S2): 404}, None),
    "no player has a record": (UNRECORDED, None),
    "listed as stopped, then no record": ({direct(S2): 404}, None),
    "nothing listed anywhere": ({OBJECTS: envelope([]), INSTANCES: envelope([])}, None),
    "no record, and one player runs": (UNRECORDED | {APP_PATH: running(active=1)}, STILL_RUNNING.format(1)),
    "no record, and one player is being attached": (UNRECORDED | {APP_PATH: running(assigned=1)}, STILL_RUNNING.format(1)),
    "one stopped, one without a record, and one runs": (
        {INSTANCES: envelope([player(S1)]), direct(S2): 404, APP_PATH: running(active=1)}, STILL_RUNNING.format(1)),
    "nothing listed, and one player runs": (
        {OBJECTS: envelope([]), INSTANCES: envelope([]), APP_PATH: running(active=1)}, STILL_RUNNING.format(1)),
    "no record and no count": (UNRECORDED | {APP_PATH: 503}, "readback is unavailable (HTTP 503)"),
    "no record and no application": (UNRECORDED | {APP_PATH: 404}, "readback is unavailable (HTTP 404)"),
    "no record and another application's count": (UNRECORDED | {APP_PATH: running(id="canary")}, BAD_COUNT),
    "no record and no health": (UNRECORDED | {APP_PATH: running(health=None)}, BAD_COUNT),
    "no record and half a count": (UNRECORDED | {APP_PATH: running(health={"instances": {"active": 0}})}, BAD_COUNT),
    "no record and a count that is text": (UNRECORDED | {APP_PATH: running(active="0")}, BAD_COUNT),
    "one without a record, one running": ({INSTANCES: envelope([]), direct(S1): 404,
                                           direct(S2): envelope(player(S2, state="running", started_at=STOP, location="canary"))},
                                          "active or lacks current exit evidence (state running, started, placed, updated "),
    "unknown state text": ({INSTANCES: envelope([player(S1), player(S2, state="canary")])},
                           "active or lacks current exit evidence (state unrecognized, not started, not placed, updated "),
    "player lookup unavailable": ({direct(S2): 503}, "readback is unavailable (HTTP 503)"),
    "player lookup refused": ({direct(S2): 403}, "readback is unavailable (HTTP 403)"),
    "player lookup unanswered": ({direct(S2): urllib.error.URLError("canary")}, "readback is unavailable (no answer)"),
    "player lookup is not JSON": ({direct(S2): b"<html>canary"}, "readback is malformed"),
    "player lookup reports failure": ({direct(S2): {"success": False, "errors": [{"code": 1000, "message": "canary"}]}},
                                      "readback is malformed"),
    "player lookup without a record": ({direct(S2): envelope(None)}, "is not that player's record"),
    "player lookup answers for another player": ({direct(S2): envelope(player(S1))}, "is not that player's record"),
    "player record of another application": ({direct(S2): envelope(player(S2, application_id="canary"))},
                                            "is not that player's record"),
    "older direct record": ({direct(S2): envelope(player(S2, stopped="2026-01-01T00:00:00Z"))}, "stale"),
    "undated record": ({direct(S2): envelope(player(S2, stopped="canary"))}, "invalid timestamp"),
    "endless player list": ({INSTANCES: envelope([player(S1)], next_page_token="canary"),
                             f"{INSTANCES}&page_token=canary": envelope([player(S2)], page_token="canary", next_page_token="canary")},
                            "inventory is incomplete"),
    "endless stored player list": ({OBJECTS: envelope([], cursor="canary"), f"{OBJECTS}&cursor=canary": envelope([], cursor="canary")},
                                   "inventory is incomplete"),
    "player list unavailable": ({INSTANCES: 404}, "readback is unavailable (HTTP 404)"),
    "stored player list unavailable": ({OBJECTS: 500}, "readback is unavailable (HTTP 500)"),
    "replaced staging version": ({REPLACED: True}, "serving staging version changed"),
}


def promote(changes, later=None):
    """Run the real promote command against synthetic Cloudflare answers, which become `later` once it waits. Returns its exit code and output."""
    env = {"CLOUDFLARE_ACCOUNT_ID": "ac" * 16, "CLOUDFLARE_API_TOKEN": "token-" + "t" * 40}
    root = f"https://api.cloudflare.com/client/v4/accounts/{env['CLOUDFLARE_ACCOUNT_ID']}"
    answers = player_evidence() | changes

    def read(request):
        answer = answers[request.full_url.removeprefix(root)]
        if isinstance(answer, int):
            raise urllib.error.HTTPError(request.full_url, answer, "canary", {}, io.BytesIO(b"canary"))
        if isinstance(answer, Exception):
            raise answer
        response = io.BytesIO(answer if isinstance(answer, bytes) else json.dumps(answer).encode())
        response.status = 200
        return response

    serving = staging(pool("0"))
    final = serving | {"id": APP} if REPLACED in changes else serving
    output = io.StringIO()
    with mock.patch.dict("os.environ", env), mock.patch.object(music, "_open", side_effect=read), \
            mock.patch.object(music, "served", side_effect=[serving, final]), \
            mock.patch.object(music, "proven", return_value={"id": 42}), mock.patch.object(music, "verify_followups"), \
            mock.patch.object(music, "committed_pool", return_value=1), \
            mock.patch.object(music.time, "sleep", side_effect=lambda _: answers.update(later or {})), \
            mock.patch.object(music, "CONFIG", str(HERE.parent / "music.wrangler.toml")), \
            contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
        code = music.main(["promote", "--sha", SHA, "--repo", REPO])
    return code, output.getvalue()


PRODUCTION_APP, PLAYER_APP, LISTENER_APP = "1" * 18, "2" * 18, "3" * 18
# Discord IDs are unsigned 64-bit integers. The last impossible one is production's app plus 2^64.
LARGEST_ID = str(2 ** 64 - 1)
IMPOSSIBLE_IDS = str(2 ** 64), "9" * 20, str(2 ** 64 + int(PRODUCTION_APP))
PLAYER, LISTENER = "cGxheWVy.synthetic.player", "bGlzdGVu.synthetic.listener"


def says(body, *headers, status=200):
    """The bytes of an answer. It declares its true length unless `headers` says otherwise."""
    headers = headers or (f"Content-Length: {len(body)}",)
    return "\r\n".join((f"HTTP/1.1 {status} canary", *headers, "", "")).encode() + body


def discord_says(*headers, body=b'{"id":"%s"}' % PLAYER_APP.encode(), status=200):
    """A change to QUALIFICATIONS in which Discord answers for the player with exactly these bytes."""
    return {"discord": {PLAYER: says(body, *headers, status=status)}}


def in_chunks(whole, *headers, sizes=None, end=b"\r\n", last=b"0\r\n\r\n", status=200):
    """The bytes of a chunked answer. By default it is one chunk, and that chunk and its ending are complete."""
    body = b""
    for size in sizes or (b"%x" % len(whole),):
        part, whole = whole[:int(size, 16)], whole[int(size, 16):]
        body += size + b"\r\n" + part + end
    return says(body + last, "Transfer-Encoding: chunked", *headers, status=status)


def discord_chunks(*headers, **parts):
    """A change to QUALIFICATIONS in which Discord answers for the player with 27 bytes in chunks."""
    return {"discord": {PLAYER: in_chunks(b'{"id":"%s"}' % PLAYER_APP.encode(), *headers, **parts)}}


def app(app_id, slot=1, kind="plain_text"):
    return {"name": f"MUSIC_BOT_APP_{slot}", "type": kind, "text": app_id}


def production(*bindings, success=True):
    return {"success": success, "result": {"bindings": [{"name": "MUSIC_BOT", "type": "durable_object_namespace"}, *bindings]}}


LIVE = production(pool("1"), app(PRODUCTION_APP))
NEVER_UPLOADED = 404
NO_APP = "production does not serve one readable Discord app ID for music slot 1"
SHARED = "shares its Discord app with production or with another staging token"
HELD = "two-music-production exists"
CHANGED = "production changed while"
CUT_SHORT = "404 for the production music Worker did not arrive in full"
ABSENT = b'{"success":false,"errors":[{"code":10007,"message":"canary"}],"messages":[],"result":null}'


GONE = says(ABSENT, status=404)
SETTINGS = json.dumps(LIVE).encode()
# Cloudflare serves production's main Worker from the account that the token reads.
ACCOUNT = {"success": True, "errors": [], "result": {"bindings": [{"name": "BOT", "type": "durable_object_namespace"}]}}
ACCOUNT_SETTINGS = json.dumps(ACCOUNT).encode()
UNREAD = "could not read the production music pool"
UNSTRUCTURED = "404 carried no structured error"
UNPROVEN = "404 does not prove that the production music Worker was never uploaded"
ELSEWHERE = "does not serve two-bot-next-production"
# http.client takes this line for the end of the headers and skips the ones after it, because `says` ends it with CR CR LF.
HIDES = "X-Other: canary\r"


class Lost(io.BytesIO):
    """The bytes of an answer whose connection then fails with `failure`."""

    def __init__(self, data, failure):
        super().__init__(data)
        self.failure = failure

    def read(self, size):
        data = super().read(size)
        if len(data) < size:
            raise self.failure
        return data


def reply(answer):
    """What _open returns or raises for `answer`: JSON, an HTTP error status, an answer's bytes, those bytes and a failure after them, or a failure."""
    if isinstance(answer, Exception):
        return answer
    if isinstance(answer, int):
        error = {"code": 10007 if answer == NEVER_UPLOADED else 10000, "message": "canary"}
        answer = says(json.dumps({"success": False, "errors": [error]}).encode(), status=answer)
    if isinstance(answer, dict):
        answer = says(json.dumps(answer).encode())
    source = Lost(*answer) if isinstance(answer, tuple) else io.BytesIO(answer)
    response = HTTPResponse(mock.Mock(makefile=lambda _: source))
    response.begin()
    if response.status < 300:
        return response
    return urllib.error.HTTPError("https://api.cloudflare.com", response.status, response.reason, response.headers, response)


def absent(old, new):
    """Cloudflare's 404 for a production that was never uploaded, with one part of its JSON replaced."""
    assert ABSENT.count(old) == 1, old
    return says(ABSENT.replace(old, new), status=404)


# What differs from a live one-player production beside a staging player and listener on their own apps, and what
# qualify must say about it. `served` lists production's answers in order; each comparison reads production twice.
QUALIFICATIONS = {
    "three different apps": ({}, None),
    "production drained to pool 0": ({"served": [production(pool("0"), app(PRODUCTION_APP))]}, None),
    "production without a pool": ({"served": [production(app(PRODUCTION_APP))]}, None),
    "production never uploaded": ({"served": [NEVER_UPLOADED], "holds": "0", "committed": 0}, None),
    "an app of a slot that production may not hold": ({"served": [production(pool("1"), app(PRODUCTION_APP), app(PLAYER_APP, slot=2))]}, None),
    "the player is production's app": ({"discord": {PLAYER: {"id": PRODUCTION_APP}}}, SHARED),
    "the listener is production's app": ({"discord": {LISTENER: {"id": PRODUCTION_APP}}}, SHARED),
    "the player is the app of a drained production": (
        {"served": [production(pool("0"), app(PRODUCTION_APP))], "discord": {PLAYER: {"id": PRODUCTION_APP}}}, SHARED),
    "the player and the listener are one app": ({"discord": {LISTENER: {"id": PLAYER_APP}}}, SHARED),
    "one app twice, production never uploaded": (
        {"served": [NEVER_UPLOADED], "holds": "0", "committed": 0, "discord": {LISTENER: {"id": PLAYER_APP}}}, SHARED),
    "production declares no app": ({"served": [production(pool("1"))]}, NO_APP),
    "a drained production declares no app": ({"served": [production(pool("0"))]}, NO_APP),
    "production's app is a secret": ({"served": [production(pool("1"), app(None, kind="secret_text"))]}, NO_APP),
    "production's app is a label": ({"served": [production(pool("1"), app("S1"))]}, NO_APP),
    "production declares two apps for one slot": ({"served": [production(pool("1"), app(PRODUCTION_APP), app("4" * 18))]}, NO_APP),
    "no staging tokens": ({"tokens": None}, "missing or disarmed"),
    "one staging token is empty": ({"tokens": f"{PLAYER},"}, "missing or disarmed"),
    "one staging token is disarmed": ({"tokens": f"{PLAYER},disarmed"}, "missing or disarmed"),
    "Discord refuses a token": ({"discord": {PLAYER: 401}}, "Discord did not say"),
    "Discord is unavailable": ({"discord": {LISTENER: urllib.error.URLError("canary")}}, "Discord did not say"),
    "Discord's answer has no ID": ({"discord": {PLAYER: {"name": "canary"}}}, "Discord did not say"),
    "Discord's answer is not JSON": (discord_says(body=b"<html>canary"), "Discord did not say"),
    "Discord's answer is chunked": (discord_says("Transfer-Encoding: chunked", body=b'1b\r\n{"id":"%s"}\r\n0\r\n\r\n' % PLAYER_APP.encode()), None),
    "Discord's answer names other things' IDs too": (
        discord_says(body=b'{"owner":{"id":"%s"},"id":"%s"}' % (PRODUCTION_APP.encode(), PLAYER_APP.encode())), None),
    "Discord's answer is one byte short": (discord_says("Content-Length: 28"), "Discord did not say"),
    "Discord's chunked answer has no end": (
        discord_says("Transfer-Encoding: chunked", body=b'1b\r\n{"id":"%s"}\r\n' % PLAYER_APP.encode()), "Discord did not say"),
    "Discord's chunked answer passes the read limit": (
        discord_says("Transfer-Encoding: chunked", body=b'2001b\r\n{"id":"%s"}%s\r\n0\r\n\r\n' % (PLAYER_APP.encode(), b" " * 131072)), "Discord did not say"),
    "Discord's answer is a list": (discord_says(body=b'[["id","%s"]]' % PLAYER_APP.encode()), "Discord did not say"),
    "Discord's answer does not declare its length": (discord_says("X-Other: canary"), "Discord did not say"),
    "Discord's answer declares two lengths": (discord_says("Content-Length: 27", "Content-Length: 28"), "Discord did not say"),
    "Discord's answer repeats its length": (discord_says("Content-Length: 27", "Content-Length: 27"), "Discord did not say"),
    "Discord's answer has a length and another coding": (
        discord_says("Content-Length: 27", "Transfer-Encoding: identity"), "Discord did not say"),
    "Discord's answer has a length and a broken chunked header": (
        discord_says("Content-Length: 27", "Transfer-Encoding : chunked"), "Discord did not say"),
    "Discord's answer hides that it is chunked": (
        discord_says("Content-Length: 27", HIDES, "Transfer-Encoding: chunked"), "Discord did not say"),
    "Discord's answer hides a second length": (discord_says("Content-Length: 27", HIDES, "Content-Length: 28"), "Discord did not say"),
    "Discord's answer starts its headers with a folded length": (
        discord_says(" Content-Length: 28", "Content-Length: 27"), "Discord did not say"),
    "Discord's answer folds a second length into another header": (
        discord_says("X-Other: canary\r\n Content-Length: 28", "Content-Length: 27"), "Discord did not say"),
    "Discord's chunks hide a length": (discord_chunks(HIDES, "Content-Length: 28"), "Discord did not say"),
    "Discord's answer comes in two chunks": (discord_chunks(sizes=(b"9", b"12")), None),
    "Discord's chunks lack the final blank line": (discord_chunks(last=b"0\r\n"), "Discord did not say"),
    "Discord's chunks stop inside a trailer": (discord_chunks(last=b"0\r\nX-Other: canary\r\n"), "Discord did not say"),
    "Discord's chunks come with a length": (discord_chunks("Content-Length: 27"), "Discord did not say"),
    "Discord's chunks come with a broken length header": (discord_chunks("Content-Length : 5"), "Discord did not say"),
    "Discord's chunks are declared twice": (discord_chunks("Transfer-Encoding: chunked"), "Discord did not say"),
    "Discord's chunk size is not plain hex": (discord_chunks(sizes=(b"0x1b",)), "Discord did not say"),
    "Discord's chunk lacks its line end": (discord_chunks(end=b"##"), "Discord did not say"),
    "Discord's answer is partial": (discord_says(status=206), "Discord did not say"),
    "Discord's answer names two apps": (
        discord_says(body=b'{"id":"%s","id":"%s"}' % (PRODUCTION_APP.encode(), PLAYER_APP.encode())), "Discord did not say"),
    "production's app changes during the check": ({"served": [LIVE, LIVE, production(pool("1"), app(PLAYER_APP))]}, CHANGED),
    "production's pool changes during the check": ({"served": [LIVE, LIVE, production(pool("0"), app(PRODUCTION_APP))]}, CHANGED),
    "production is uploaded during the check": ({"served": [NEVER_UPLOADED, LIVE], "holds": "0", "committed": 0}, HELD),
    "production becomes unreadable during the check": ({"served": [LIVE, LIVE, LIVE, 503]}, "could not read the production music pool"),
    "production's 404 has its declared length": ({"served": [GONE]}, None),
    "production's 404 is one byte short": ({"served": [says(ABSENT, f"Content-Length: {len(ABSENT) + 1}", status=404)]}, CUT_SHORT),
    "production's second 404 is one byte short": ({"served": [GONE, says(ABSENT, f"Content-Length: {len(ABSENT) + 1}", status=404)]}, CUT_SHORT),
    "production's 404 is longer than the read limit": ({"served": [says(ABSENT + b" " * 65536, status=404)]}, CUT_SHORT),
    "production's 404 is reset": ({"served": [(says(b"", "Content-Length: 40", status=404), ConnectionResetError("canary"))]}, CUT_SHORT),
    "production's 404 is interrupted": ({"served": [(says(b"", "Content-Length: 40", status=404), IncompleteRead(b"canary"))]}, CUT_SHORT),
    "production's 404 is nested too deeply": ({"served": [says(b"[" * 60000, status=404)]}, UNSTRUCTURED),
    "production's 404 comes in chunks": ({"served": [in_chunks(ABSENT, status=404)]}, None),
    "production's 404 lacks the final blank line": ({"served": [in_chunks(ABSENT, last=b"0\r\n", status=404)]}, CUT_SHORT),
    "production's 404 repeats its length": ({"served": [says(ABSENT, *[f"Content-Length: {len(ABSENT)}"] * 2, status=404)]}, CUT_SHORT),
    "production's 404 does not declare its length": ({"served": [says(ABSENT, "X-Other: canary", status=404)]}, CUT_SHORT),
    "production's 404 hides that it is chunked": (
        {"served": [says(ABSENT, f"Content-Length: {len(ABSENT)}", HIDES, "Transfer-Encoding: chunked", status=404)]}, CUT_SHORT),
    "production's 404 gives one error two codes": ({"served": [says(b'{"errors":[{"code":10000,"code":10007}]}', status=404)]}, UNSTRUCTURED),
    "production's 404 has two error lists": ({"served": [says(b'{"errors":[],' + ABSENT[1:], status=404)]}, UNSTRUCTURED),
    "production's 404 gives another code": ({"served": [absent(b"10007", b"10000")]}, UNPROVEN),
    "production's 404 gives the code as a fraction": ({"served": [absent(b"10007", b"10007.000000000000001")]}, UNPROVEN),
    "production's 404 gives the code as text": ({"served": [absent(b"10007", b'"10007"')]}, UNPROVEN),
    "production's 404 gives a second error": ({"served": [absent(b"[{", b'[{"code":10000},{')]}, UNPROVEN),
    "production's 404 reports success": ({"served": [absent(b"false", b"true")]}, UNPROVEN),
    "production's 404 does not report failure": ({"served": [absent(b'"success":false,', b"")]}, UNPROVEN),
    "production's 404 carries settings": ({"served": [absent(b"null", json.dumps(LIVE["result"]).encode())]}, UNPROVEN),
    "production's 404 carries an empty result": ({"served": [absent(b"null", b"{}")]}, UNPROVEN),
    "production's 404 is null": ({"served": [says(b"null", status=404)]}, UNPROVEN),
    "production's second 404 reports success": ({"served": [GONE, absent(b"false", b"true")]}, UNPROVEN),
    "production's settings follow a 404 that carries the player's app": (
        {"served": [absent(b"null", json.dumps(production(app(PLAYER_APP))["result"]).encode()), LIVE]}, UNPROVEN),
    "the account's answer is one byte short": (
        {"account": says(ACCOUNT_SETTINGS, f"Content-Length: {len(ACCOUNT_SETTINGS) + 1}")}, ELSEWHERE),
    "the account's answer is partial": ({"account": says(ACCOUNT_SETTINGS, status=206)}, ELSEWHERE),
    "the account's answer is null": ({"account": says(b"null")}, ELSEWHERE),
    "the account's answer is empty": ({"account": {}}, ELSEWHERE),
    "the account's answer reports failure": ({"account": ACCOUNT | {"success": False}}, ELSEWHERE),
    "the account's answer reports success and an error": ({"account": ACCOUNT | {"errors": [{"code": 10000}]}}, ELSEWHERE),
    "the account's answer has no settings": ({"account": ACCOUNT | {"result": None}}, ELSEWHERE),
    "the account's answer has no bindings": ({"account": ACCOUNT | {"result": {"bindings": []}}}, ELSEWHERE),
    "the account's answer says that the Worker is missing": ({"account": says(ABSENT)}, ELSEWHERE),
    "production's status line is cut": ({"served": [BadStatusLine("canary")]}, "could not reach Cloudflare"),
    "production serves two players": ({"served": [production(pool("2"), app(PRODUCTION_APP))]}, HELD),
    "main commits two players": ({"committed": 2}, "main commits a production pool above 1"),
    "main commits a player and staging needs every app": ({"served": [NEVER_UPLOADED], "holds": "0"}, "main commits a production pool above 0"),
    "production exists and staging needs every app": ({"holds": "0", "committed": 0}, HELD),
    "production's settings report failure": ({"served": [production(pool("1"), app(PRODUCTION_APP), success=False)]}, HELD),
    "production's settings report success and an error": ({"served": [LIVE | {"errors": [{"code": 10000, "message": "canary"}]}]}, HELD),
    "production's settings come in chunks": ({"served": [in_chunks(SETTINGS)]}, None),
    "production's settings are one byte short": ({"served": [says(SETTINGS, f"Content-Length: {len(SETTINGS) + 1}")]}, UNREAD),
    "production's settings lack the final blank line": ({"served": [in_chunks(SETTINGS, last=b"0\r\n")]}, UNREAD),
    "production's last settings lack the final blank line": ({"served": [LIVE, LIVE, LIVE, in_chunks(SETTINGS, last=b"0\r\n")]}, UNREAD),
    "production's settings repeat their length": ({"served": [says(SETTINGS, *[f"Content-Length: {len(SETTINGS)}"] * 2)]}, UNREAD),
    "production's settings hide a second length": (
        {"served": [says(SETTINGS, f"Content-Length: {len(SETTINGS)}", HIDES, "Content-Length: 9")]}, UNREAD),
    "production's settings are partial": ({"served": [says(SETTINGS, status=206)]}, UNREAD),
    "production's settings give one variable two apps": (
        {"served": [says(SETTINGS.replace(b'"text": "111', b'"text": "%s", "text": "111' % PLAYER_APP.encode()))]}, UNREAD),
    "production's settings have two results": ({"served": [says(b'{"result":{"bindings":[]},' + SETTINGS[1:])]}, UNREAD),
    "production's app is blank": ({"served": [production(pool("1"), app(""))]}, NO_APP),
    "the player's app is the largest ID": ({"discord": {PLAYER: {"id": LARGEST_ID}}}, None),
    "production's app is the largest ID": ({"served": [production(pool("1"), app(LARGEST_ID))]}, None),
    "the player is production's app, the largest ID": (
        {"served": [production(pool("1"), app(LARGEST_ID))], "discord": {PLAYER: {"id": LARGEST_ID}}}, SHARED),
    "production is not a music Worker": ({"served": [{"success": True, "result": {"bindings": [pool("1"), app(PRODUCTION_APP)]}}]}, HELD),
}


for impossible in IMPOSSIBLE_IDS:
    QUALIFICATIONS |= {
        f"the player's app is {impossible}": ({"discord": {PLAYER: {"id": impossible}}}, "Discord did not say"),
        f"the listener's app is {impossible}": ({"discord": {LISTENER: {"id": impossible}}}, "Discord did not say"),
        f"the player's app is {impossible}, production never uploaded": (
            {"served": [NEVER_UPLOADED], "holds": "0", "committed": 0, "discord": {PLAYER: {"id": impossible}}}, "Discord did not say"),
        f"production's app is {impossible}": ({"served": [production(pool("1"), app(impossible))]}, NO_APP),
        f"production's app becomes {impossible} during the check": ({"served": [LIVE, LIVE, production(pool("1"), app(impossible))]}, NO_APP),
    }


def qualify(served=(LIVE,), discord=None, account=ACCOUNT, tokens=f"{PLAYER},{LISTENER}", holds="1", committed=1):
    """Run the real qualify command against synthetic Cloudflare and Discord answers. Returns its exit code and output."""
    served = list(served)
    discord = {PLAYER: {"id": PLAYER_APP}, LISTENER: {"id": LISTENER_APP}} | (discord or {})

    def read(request):
        url = request.full_url
        if url == "https://discord.com/api/v10/applications/@me":
            answer = discord[request.get_header("Authorization").removeprefix("Bot ")]
        elif url.endswith("/workers/scripts/two-bot-next-production/settings"):
            answer = account
        else:
            assert url.endswith("/workers/scripts/two-music-production/settings"), url
            answer = served.pop(0) if len(served) > 1 else served[0]
        answer = reply(answer)
        if isinstance(answer, Exception):
            raise answer
        return answer

    env = {"CLOUDFLARE_ACCOUNT_ID": "ac" * 16, "PRODUCTION_PROBE_CLOUDFLARE_API_TOKEN": "p" * 40}
    output = io.StringIO()
    with mock.patch.dict("os.environ", env | ({} if tokens is None else {"STAGING_APP_TOKENS": tokens}), clear=True), \
            mock.patch.object(music, "_open", side_effect=read), mock.patch.object(music, "committed_pool", return_value=committed), \
            mock.patch.object(music, "CONFIG", str(HERE.parent / "music.wrangler.toml")), \
            contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
        code = music.main(["qualify", "--production-holds", holds])
    return code, output.getvalue()


class MusicDeployTest(unittest.TestCase):
    def test_promote_says_which_player_blocks_it_and_prints_no_provider_detail(self):
        for name, (changes, refusal) in HANDOFFS.items():
            with self.subTest(name):
                code, output = promote(changes)
                self.assertEqual(code, 0 if refusal is None else 1, output)
                self.assertIn(refusal or "handoff verified", output)
                for private in (S1, S2, APP, NS, STOP, "canary", "ac" * 16, "token-"):
                    self.assertNotIn(private, output)

    def test_a_player_whose_record_is_gone_waits_with_the_others_and_blocks_only_while_one_runs(self):
        settling = lambda actor: player(actor, state="inactive", stopped=MINUTE_AGO)
        one_runs = {APP_PATH: running(active=1)}
        for known, late in ((S1, S2), (S2, S1)):  # promote reads S1 first.
            after = {INSTANCES: envelope([settled(late)]), direct(late): envelope(settled(late)), direct(known): 404}
            for name, record in {"before the wait": 404, "during the wait": envelope(player(known))}.items():
                before = {INSTANCES: envelope([settling(late)]), direct(late): envelope(settling(late)), direct(known): record}
                with self.subTest("its record goes " + name, known=known[0]):
                    code, output = promote(before, after)
                    self.assertEqual(code, 0, output)
                    self.assertEqual(output.count("waiting"), 1)
                    code, output = promote(before, after | one_runs)
                    self.assertEqual(code, 1, output)
                    self.assertIn(STILL_RUNNING.format(1), output)
            with self.subTest("one runs already, so nothing is waited for", known=known[0]):
                code, output = promote(after | one_runs | {INSTANCES: envelope([settling(late)]), direct(late): envelope(settling(late))})
                self.assertEqual(code, 1, output)
                self.assertEqual(output.count("waiting"), 0)
            stopped = {INSTANCES: envelope([player(known), settling(late)]), direct(late): envelope(settling(late))}
            late_only = after | {OBJECTS: envelope([{"id": late, "hasStoredData": True}]), direct(known): envelope(player(known))}
            with self.subTest("it leaves the lists but keeps its exit record", known=known[0]):
                self.assertEqual(promote(stopped, late_only)[0], 0)
            with self.subTest("it leaves the lists and settles again", known=known[0]):
                code, output = promote(stopped, late_only | {direct(known): envelope(settling(known))})
                self.assertEqual(code, 1, output)
                self.assertIn("state inactive", output)

    def test_a_settling_player_is_still_waited_for_when_no_record_is_missing(self):
        settling = player(S1, state="inactive", stopped=MINUTE_AGO)
        running = envelope(player(S2, state="running", started_at=STOP))
        after = {INSTANCES: envelope([settled(S1), player(S2)]), direct(S1): envelope(settled(S1)), direct(S2): envelope(player(S2))}
        for name, other in {"stopped": envelope(player(S2)), "still running": running, "not readable yet": 503}.items():
            for listed in ([settling, player(S2)], [player(S2)]):
                with self.subTest(name, settling_is_listed=len(listed) == 2):
                    code, output = promote({INSTANCES: envelope(listed), direct(S1): envelope(settling), direct(S2): other}, after)
                    self.assertEqual(code, 0, output)
                    self.assertEqual(output.count("waiting"), 1)

    def test_catalogue_evidence_refuses_equal_count_mismatches_and_wrong_versions(self):
        version_id = "00000000-0000-4000-8000-000000000001"
        intended = {"count": 2, "sha256": "a" * 64}
        different = {"count": 2, "sha256": "b" * 64}
        env = {"EXPECTED_CATALOGUE": "2:" + "a" * 64, "MUSIC_CATALOGUE_HMAC": "a" * 64,
               "MUSIC_CATALOGUE_ORIGIN": "https://music.example.com", "GITHUB_STEP_SUMMARY": ""}
        for account, search, served_id, mode, error in (
                (intended, intended, version_id, "valid", None),
                (different, intended, version_id, "valid", "counts or digests differ"),
                (intended, different, version_id, "valid", "counts or digests differ"),
                (intended, intended, "other", "valid", "could not verify the serving Worker"),
                (intended, intended, version_id, "unsigned", "receipt authentication failed"),
                (intended, intended, version_id, "replayed", "receipt authentication failed"),
                (intended, intended, version_id, "tampered", "receipt authentication failed"),
                ({**intended, "private": "canary"}, intended, version_id, "valid", "malformed catalogue evidence")):
            def open_probe(request):
                raw = json.dumps({"account": account, "search": search}).encode()
                nonce = request.get_header("X-music-nonce") if mode != "replayed" else "0" * 32
                message = f"two-music-catalogue-receipt-v1\n{nonce}\n{served_id}\n".encode() + raw
                response = io.BytesIO(raw + b" " if mode == "tampered" else raw)
                response.status = 200
                response.headers = {"x-music-version-id": served_id}
                if mode != "unsigned":
                    response.headers["x-music-receipt-mac"] = hmac.digest(
                        bytes.fromhex(env["MUSIC_CATALOGUE_HMAC"]), message, "sha256").hex()
                return response

            live = {**version(), "id": version_id}
            stdout = io.StringIO()
            verdict = self.assertRaisesRegex(music.Refused, error) if error else contextlib.nullcontext()
            with (mock.patch.dict("os.environ", env), mock.patch.object(music, "served", return_value=live),
                  mock.patch.object(music, "proven"), mock.patch.object(music, "_open", side_effect=open_probe),
                  contextlib.redirect_stdout(stdout)):
                with verdict:
                    music.verify_catalogue("staging", SHA, REPO)
                if not error:
                    self.assertEqual(json.loads(stdout.getvalue()), dict.fromkeys(("account", "search", "intended"), intended))
                self.assertNotIn("canary", stdout.getvalue())

    def test_single_version_refuses_splits(self):
        self.assertEqual(music.single_version({"versions": [{"version_id": "v1", "percentage": 100}]}), "v1")
        for status in ({}, {"versions": []}, {"versions": [{"version_id": "v1", "percentage": 90}]},
                       {"versions": [{"version_id": "v1", "percentage": 50}, {"version_id": "v2", "percentage": 50}]}):
            with self.subTest(status=status), self.assertRaises(music.Refused):
                music.single_version(status)

    def test_tag_must_match_exact_sha(self):
        self.assertEqual(music.require_tag(version(), SHA), "music staging run 42")
        for bad in (version(tag="b" * 40), version(tag=None), {}):
            with self.subTest(bad=bad), self.assertRaises(music.Refused):
                music.require_tag(bad, SHA)

    def test_uploader_must_be_a_successful_dispatch_of_the_named_action_on_main(self):
        self.assertEqual(music.uploader("music staging run 42", {"staging"}), ("staging", "42"))
        self.assertEqual(music.uploader("music drain run 42", {"production", "drain"}), ("drain", "42"))
        for message in ("", "music production run 42", "music staging run 0", "music staging run 42 x"):
            with self.subTest(message=message), self.assertRaises(music.Refused):
                music.uploader(message, {"staging"})
        with self.assertRaises(music.Refused):
            music.uploader("music staging run 42", {"production", "drain"})
        music.require_run(run(), "staging", "42", SHA, REPO)
        music.require_run(run(display_title=f"music drain {SHA}"), "drain", "42", SHA, REPO)
        music.require_run(run(display_title=f"music production {SHA}", conclusion="failure"), "production", "42", SHA, REPO)
        with self.assertRaises(music.Refused):
            music.require_run(run(display_title=f"music production {SHA}", conclusion="skipped"), "production", "42", SHA, REPO)
        for change in ({"id": 43}, {"path": ".github/workflows/other.yml"}, {"event": "push"},
                       {"head_branch": "feat/x"}, {"head_repository": {"full_name": "fork/two-bot-next"}},
                       {"display_title": f"music production {SHA}"}, {"display_title": f"music staging {'b' * 40}"},
                       {"run_attempt": 2}, {"status": "in_progress"}, {"conclusion": "failure"}):
            with self.subTest(change=change), self.assertRaises(music.Refused):
                music.require_run(run(**change), "staging", "42", SHA, REPO)

    def test_live_pool_fails_closed_on_unreadable_values(self):
        self.assertEqual(music.live_pool(version()), 0)
        self.assertEqual(music.live_pool(version(bindings=[pool("0")])), 0)
        self.assertEqual(music.live_pool(version(bindings=[pool("3")])), 3)
        self.assertIsNone(music.live_pool(version(bindings=[pool(None, "secret_text")])))
        self.assertIsNone(music.live_pool(version(bindings=[pool("invalid")])))
        self.assertIsNone(music.live_pool(version(bindings=[None])))
        self.assertIsNone(music.live_pool({}))

    def test_production_pool_needs_a_drained_staging(self):
        with mock.patch.object(music, "cloudflare_evidence") as read:
            music.require_handoff(0, None)
            for candidate in (None, staging(pool("1")), staging(pool(None, "secret_text")), staging(pool("invalid"))):
                with self.subTest(candidate=candidate), self.assertRaisesRegex(music.Refused, "drain it"):
                    music.require_handoff(3, candidate)
            read.assert_not_called()

    def test_promote_requires_the_protected_run_and_fresh_exits_for_all_staging_players(self):
        evidence = player_evidence()
        unrelated, app = evidence[APPLICATIONS]["result"]
        evidence[APPLICATIONS] = envelope([unrelated], next_page_token="app-2")
        evidence[f"{APPLICATIONS}&page_token=app-2"] = envelope([app], page_token="app-2")
        evidence[INSTANCES] = envelope([player(S1)], next_page_token="next/+page")
        evidence[f"{INSTANCES}&page_token=next%2F%2Bpage"] = envelope([player(S2)], page_token="next/+page")
        env = {"CLOUDFLARE_ACCOUNT_ID": "a" * 32, "CLOUDFLARE_API_TOKEN": "t" * 40}
        root = f"https://api.cloudflare.com/client/v4/accounts/{env['CLOUDFLARE_ACCOUNT_ID']}"
        fetched = []

        def read(request):
            self.assertTrue(request.full_url.startswith(root))
            self.assertEqual(request.get_header("Cache-control"), "no-cache")
            self.assertEqual(request.get_method(), "GET")
            path = request.full_url.removeprefix(root)
            fetched.append(path)
            response = io.BytesIO(json.dumps(evidence[path]).encode())
            response.status = 200
            return response

        candidate = staging(pool("0"))
        with mock.patch.dict("os.environ", env), mock.patch.object(music, "_open", side_effect=read), \
                mock.patch.object(music, "served", return_value=candidate) as served, \
                mock.patch.object(music.subprocess, "run") as gh, mock.patch.object(music, "verify_followups"), \
                mock.patch.object(music, "committed_pool", return_value=3), \
                mock.patch.object(music, "CONFIG", str(HERE.parent / "music.wrangler.toml")):
            args = ["promote", "--sha", SHA, "--repo", REPO]
            gh.return_value.stdout = json.dumps(run(conclusion="failure"))
            self.assertEqual(music.main(args), 1)
            self.assertEqual(fetched, [])
            served.reset_mock()
            gh.return_value.stdout = json.dumps(run())
            self.assertEqual(music.main(args), 0)
            self.assertEqual(served.call_args_list, [mock.call("staging"), mock.call("staging")])
            gh.assert_called_with(["gh", "api", f"repos/{REPO}/actions/runs/42/attempts/1"],
                                  check=True, capture_output=True, text=True)
            self.assertEqual(set(fetched), set(evidence) - {APP_PATH})  # Every player has a record, so no count is needed.

    def test_production_refuses_missing_active_stale_or_wrong_staging_exit_evidence(self):
        candidate = staging()
        cases = [
            (APPLICATIONS, envelope([{"id": APP, "durable_objects": {"namespace_id": "c" * 32}}]),
             "application is missing"),
            (OBJECTS, envelope([], cursor="repeated"), "incomplete"),
            (INSTANCES, envelope([], page_token="wrong-page"), "incomplete"),
            (INSTANCES, envelope([player(S1), player(S2, state="running")]), "active"),
            (INSTANCES, envelope([player(S1), player(S2, state="stopping")]), "active"),
            (INSTANCES, envelope([player(S1), player(S2, state="inactive", stopped=MINUTE_AGO)]), "active"),
            (INSTANCES, envelope([player(S1), player(S2, application_id="production")]), "not that player's record"),
            (INSTANCES, envelope([player(S1), player(S2, started_at="2026-01-03T00:00:00Z")]), "current"),
            (f"{APP_PATH}/instances/{S2}", envelope(None), "not that player's record"),
            (f"{APP_PATH}/instances/{S2}", envelope(player(S1)), "not that player's record"),
            (f"{APP_PATH}/instances/{S2}", envelope(player(S2, state="running")), "current"),
            (f"{APP_PATH}/instances/{S2}", envelope(player(S2, stopped="2026-01-01T00:00:00Z")), "stale"),
            (f"{APP_PATH}/instances/{S2}", envelope(player(S2, stopped="2999-01-01T00:00:00Z")), "current"),
            (f"{APP_PATH}/instances/{S2}", envelope(player(S2, stopped="2026-01-02T03:04:05")), "timestamp"),
        ]
        for path, replacement, expected in cases:
            evidence = player_evidence() | {path: replacement}
            if path == OBJECTS:
                evidence[f"{OBJECTS}&cursor=repeated"] = replacement
            with self.subTest(path=path, expected=expected), \
                    mock.patch.object(music, "cloudflare_evidence", side_effect=evidence.__getitem__), \
                    mock.patch.object(music.time, "sleep"), \
                    self.assertRaisesRegex(music.Refused, expected):
                music.require_handoff(3, candidate)

    def test_a_refusal_describes_the_record_without_its_values(self):
        began = (datetime.now(timezone.utc) - timedelta(seconds=25)).strftime("%Y-%m-%dT%H:%M:%SZ")
        for row, expected in (
                (player(S1, state="running", stopped=began, started_at=began, location="ENAM"),
                 r"\(state running, started, placed, updated 2\ds ago\)"),
                (player(S1, state="inactive", stopped=began),
                 r"\(state inactive, not started, not placed, updated 2\ds ago\)"),
                (player(S1, status=None),
                 r"\(state unrecognized, not started, not placed, updated at an unknown time\)")):
            with self.subTest(row=row), self.assertRaisesRegex(music.Refused, expected):
                music.terminal_record(row, S1, APP)

    def test_a_fresh_inactive_record_is_waited_for_until_it_settles_and_nothing_else_is(self):
        direct = f"{APP_PATH}/instances/{S2}"
        age = lambda seconds: (datetime.now(timezone.utc) - timedelta(seconds=seconds)).strftime("%Y-%m-%dT%H:%M:%S.%fZ")
        fresh = player(S2, state="inactive", stopped=age(30))
        settled = player(S2, state="inactive", stopped=age(700))
        young = player_evidence() | {INSTANCES: envelope([player(S1), fresh]), direct: envelope(fresh)}
        old = player_evidence() | {INSTANCES: envelope([player(S1), settled]), direct: envelope(settled)}
        current = [young]
        def evidence(path):
            return current[0][path]
        def sleep(seconds):
            self.assertTrue(500 < seconds < 600)
            current[0] = old
        with mock.patch.object(music, "cloudflare_evidence", side_effect=evidence), \
                mock.patch.object(music.time, "sleep", side_effect=sleep) as slept:
            music.verify_player_exits_once_settled(NS, APP)
        slept.assert_called_once()
        running = player_evidence() | {INSTANCES: envelope([player(S1), player(S2, state="running")])}
        with mock.patch.object(music, "cloudflare_evidence", side_effect=running.__getitem__), \
                mock.patch.object(music.time, "sleep") as slept, self.assertRaises(music.Refused):
            music.verify_player_exits_once_settled(NS, APP)
        slept.assert_not_called()

    def test_a_settled_inactive_exit_requires_the_same_live_record_in_both_reads(self):
        inactive = player(S2, state="inactive")
        direct = f"{APP_PATH}/instances/{S2}"
        evidence = player_evidence() | {INSTANCES: envelope([player(S1), inactive]), direct: envelope(inactive)}
        with mock.patch.object(music, "cloudflare_evidence", side_effect=evidence.__getitem__):
            music.verify_player_exits(NS, APP)
            rejected = (
                {direct: envelope(player(S2, state="inactive", stopped="2026-01-02T03:04:06Z"))},
                {direct: envelope(player(S2, state="running"))},
                {direct: envelope(player(S2, state="stopped"))},
                {direct: envelope(player(S2, state="inactive", started_at=STOP))},
                {direct: envelope(player(S2, state="inactive", location="ENAM"))},
                {INSTANCES: envelope([player(S1, state="inactive"), inactive])},
                {INSTANCES: envelope([player(S1)])},
            )
            for overrides in rejected:
                with self.subTest(overrides=overrides), \
                        mock.patch.object(music, "cloudflare_evidence", side_effect=(evidence | overrides).__getitem__), \
                        self.assertRaises(music.Refused):
                    music.verify_player_exits(NS, APP)

    def test_persisted_player_missing_from_list_needs_a_direct_exit_record(self):
        evidence = player_evidence() | {INSTANCES: envelope([player(S1)])}
        with mock.patch.object(music, "cloudflare_evidence", side_effect=evidence.__getitem__):
            music.verify_player_exits(NS, APP)
            evidence[f"{APP_PATH}/instances/{S2}"] = envelope(None)
            with self.assertRaisesRegex(music.Refused, "not that player's record"):
                music.verify_player_exits(NS, APP)

    def test_served_version_must_match_the_deployment(self):
        deployment = {"versions": [{"version_id": VERSION, "percentage": 100}]}
        with mock.patch.object(music, "wrangler", side_effect=[deployment, version()]):
            with self.assertRaisesRegex(music.Refused, "different staging music Worker version"):
                music.served("staging")

    def test_handoff_requires_the_same_serving_version_and_staging_namespace(self):
        candidate = staging()
        for binding in (stage_binding(script_name="two-music-production"), stage_binding(environment="production")):
            wrong = version(bindings=[binding]) | {"id": VERSION}
            with self.assertRaisesRegex(music.Refused, "staging version has no unambiguous"):
                music.require_handoff(3, wrong)
        evidence = player_evidence()
        with mock.patch.object(music, "cloudflare_evidence", side_effect=evidence.__getitem__), \
                mock.patch.object(music, "served", return_value=staging(pool("1")) | {"id": "replacement"}), \
                self.assertRaisesRegex(music.Refused, "serving staging version changed"):
            music.require_handoff(3, candidate)

    def test_cloudflare_durable_object_roster_accepts_success_without_errors_array(self):
        env = {"CLOUDFLARE_ACCOUNT_ID": "a" * 32, "CLOUDFLARE_API_TOKEN": "t" * 40}
        objects = [{"id": S1, "hasStoredData": True}]
        path = f"/workers/durable_objects/namespaces/{NS}/objects"
        response = {"success": True, "result": objects, "result_info": {"count": 1, "cursor": ""}}
        with mock.patch.dict("os.environ", env), mock.patch.object(music, "_open") as open_response:
            for envelope_fields in (response, response | {"errors": None}):
                with self.subTest(envelope_fields=envelope_fields):
                    reply = io.BytesIO(json.dumps(envelope_fields).encode())
                    reply.status = 200
                    open_response.return_value = reply
                    self.assertEqual(music.inventory(path, "cursor", "cursor", "limit"), objects)

    def test_cloudflare_player_readback_refuses_unavailable_or_malformed_responses(self):
        env = {"CLOUDFLARE_ACCOUNT_ID": "a" * 32, "CLOUDFLARE_API_TOKEN": "t" * 40}
        with mock.patch.dict("os.environ", env), mock.patch.object(music, "_open") as open_response:
            for body in (b"{", b'{"success":false,"errors":[]}', b'{"success":true,"errors":[{}]}',
                         b'{"success":true,"errors":{}}', b'{"success":true,"errors":false}',
                         b" " * ((2 << 20) + 1)):
                reply = io.BytesIO(body)
                reply.status = 200
                open_response.return_value = reply
                with self.assertRaisesRegex(music.Refused, "readback is malformed"):
                    music.cloudflare_evidence(INSTANCES)
            open_response.side_effect = urllib.error.HTTPError("https://api.cloudflare.com", 404, "missing", {}, None)
            with self.assertRaisesRegex(music.NotFound, r"readback is unavailable \(HTTP 404\)"):
                music.cloudflare_evidence(INSTANCES)

    def test_cli_refuses_a_short_sha_before_reading_cloudflare(self):
        for check in ("live", "promote", "drain"):
            self.assertEqual(music.main([check, "--sha", "abc"]), 1)

    def test_live_binds_this_runs_upload_and_its_pool(self):
        served, music.served = music.served, lambda env: version(message="music production run 7", bindings=[pool("3")])
        try:
            live = ["live", "--sha", SHA, "--run", "music production run 7"]
            self.assertEqual(music.main(live + ["--pool", "3"]), 0)
            self.assertEqual(music.main(live[:3] + ["--run", "music production run 6"]), 1)
            self.assertEqual(music.main(live + ["--pool", "committed"]), 1)
        finally:
            music.served = served

    def test_qualify_starts_staging_only_on_discord_apps_that_production_cannot_hold(self):
        for name, (changes, refusal) in QUALIFICATIONS.items():
            with self.subTest(name):
                code, output = qualify(**changes)
                self.assertEqual(code, 0 if refusal is None else 1, output)
                self.assertIn(refusal or "on other Discord apps than staging's", output)
                for private in (PRODUCTION_APP, PLAYER_APP, LISTENER_APP, LARGEST_ID, *IMPOSSIBLE_IDS, PLAYER, LISTENER, "canary"):
                    self.assertNotIn(private, output)

    def test_only_a_structured_404_10007_proves_production_absent(self):
        def answer(status, body):
            def urlopen(request):
                if request.full_url.endswith("/workers/scripts/two-bot-next-production/settings"):
                    return reply(ACCOUNT)
                self.assertIn("/workers/scripts/two-music-production/settings", request.full_url)
                if status == 200:
                    return reply({})
                raise reply(says(body.encode(), status=status))
            return urlopen
        env = {"CLOUDFLARE_ACCOUNT_ID": "a" * 32, "PRODUCTION_PROBE_CLOUDFLARE_API_TOKEN": "p" * 40,
               "CLOUDFLARE_API_TOKEN": "t" * 40}
        cases = [(404, '{"success":false,"errors":[{"code":10007}]}', True), (200, "{}", False)]
        for status, body, expected in cases:
            with self.subTest(status=status, body=body), mock.patch.dict("os.environ", env), \
                    mock.patch.object(music, "_open", answer(status, body)):
                self.assertEqual(music.production_absent(), expected)
        for status, body in [(403, '{"success":false,"errors":[{"code":10000,"message":"[code: 10007]"}]}'), (404, "not json"),
                             (404, '{"success":false,"errors":[{"code":10000}]}'), (404, '{"success":false,"errors":[{"code":10007},{"code":1}]}')]:
            with self.subTest(status=status, body=body), mock.patch.dict("os.environ", env), \
                    mock.patch.object(music, "_open", answer(status, body)), self.assertRaises(music.Refused):
                music.production_absent()
        def other_account(request):
            raise reply(NEVER_UPLOADED)
        with mock.patch.dict("os.environ", env), mock.patch.object(music, "_open", other_account), \
                self.assertRaises(music.Refused):
            music.production_absent()
        with mock.patch.dict("os.environ", env), mock.patch.object(music, "_open", side_effect=BadStatusLine("canary")), \
                self.assertRaises(music.Refused):
            music.production_absent()
        for token in ("", "p" * 40 + "\n", "Bearer " + "p" * 40):
            with mock.patch.dict("os.environ", {**env, "PRODUCTION_PROBE_CLOUDFLARE_API_TOKEN": token}), \
                    self.assertRaises(music.Refused):
                music.production_absent()
        only_staging = {k: v for k, v in env.items() if k != "PRODUCTION_PROBE_CLOUDFLARE_API_TOKEN"}
        with mock.patch.dict("os.environ", only_staging, clear=True), self.assertRaises(music.Refused):
            music.production_absent()
        seen = []
        def record(request):
            seen.append(request.get_header("Authorization"))
            return reply(ACCOUNT)
        with mock.patch.dict("os.environ", env), mock.patch.object(music, "_open", record):
            music.production_absent()
        self.assertEqual(seen, ["Bearer " + "p" * 40] * 2)
        with mock.patch.dict("os.environ", {"CLOUDFLARE_ACCOUNT_ID": "", "PRODUCTION_PROBE_CLOUDFLARE_API_TOKEN": ""},
                             clear=True), self.assertRaises(music.Refused):
            music.production_absent()

    def test_every_error_response_is_closed_and_not_left_to_garbage_collection(self):
        # Python 3.14 prints the provider's text when it has to clean up a response. Each error is held here, so only the check can close it.
        env = {"CLOUDFLARE_ACCOUNT_ID": "a" * 32, "CLOUDFLARE_API_TOKEN": "t" * 40, "PRODUCTION_PROBE_CLOUDFLARE_API_TOKEN": "p" * 40,
               "EXPECTED_CATALOGUE": "1:" + "a" * 64, "MUSIC_CATALOGUE_HMAC": "a" * 64, "MUSIC_CATALOGUE_ORIGIN": "https://music.example.com"}
        for name, check, earlier, status, refused in (
                ("Discord rejects a token", lambda: music.discord_app(PLAYER), [], 401, True),
                ("the account has no production bot", music.production_absent, [], 404, True),
                ("production music was never uploaded", music.production_absent, [ACCOUNT], 404, False),
                ("production music is forbidden", music.production_absent, [ACCOUNT], 403, True),
                ("production music is unavailable", music.production_version, [], 503, True),
                ("the delivery settings are forbidden", lambda: music.followups_settings("/settings"), [], 403, True),
                ("a player has no record", lambda: music.cloudflare_evidence(INSTANCES), [], 404, True),
                ("the catalogue probe fails", lambda: music.verify_catalogue("staging", SHA, REPO), [], 500, True)):
            error = reply(status)
            with self.subTest(name), mock.patch.dict("os.environ", env), mock.patch.object(music, "proven"), \
                    mock.patch.object(music, "served", return_value={"id": VERSION}), \
                    mock.patch.object(music, "_open", side_effect=[*map(reply, earlier), error]):
                with self.assertRaises(music.Refused) if refused else contextlib.nullcontext():
                    check()
                self.assertTrue(error.fp.closed)
        short = says(b"", "Content-Length: 40", status=404)
        for answer in ((short, ConnectionResetError("canary")), (short, IncompleteRead(b"canary")), short, in_chunks(ABSENT, last=b"", status=404)):
            error = reply(answer)
            with self.subTest(answer=answer), mock.patch.dict("os.environ", env), \
                    mock.patch.object(music, "_open", side_effect=[reply(ACCOUNT), error]):
                self.assertRaises(music.Refused, music.production_absent)
                self.assertTrue(error.fp.closed)

    def test_the_cloudflare_client_never_follows_a_redirect(self):
        request = urllib.request.Request("https://api.cloudflare.com/x", headers={"Authorization": "Bearer t"})
        self.assertIsNone(music._NoRedirect().redirect_request(request, None, 302, "Found", {}, "https://elsewhere.invalid/"))

    def test_followups_requires_served_sha_and_disabled_telemetry(self):
        general = {"logpush": False, "tail_consumers": []}
        disabled = {"enabled": False, "logs": {"enabled": False, "invocation_logs": False},
                    "traces": {"enabled": False}}
        explicit_null = {"observability": None, "logpush": False, "tail_consumers": None}
        env = {"CLOUDFLARE_ACCOUNT_ID": "a" * 32, "CLOUDFLARE_API_TOKEN": "t" * 40}

        def settings(script, worker=general):
            def open_settings(request):
                path = "/workers/scripts/two-music-followups-staging/"
                results = {path + "script-settings": script, path + "settings": worker}
                suffix = request.full_url.split("/accounts/" + "a" * 32, 1)[-1]
                return io.BytesIO(json.dumps({"success": True, "result": results[suffix]}).encode())
            return open_settings

        with mock.patch.dict("os.environ", env), mock.patch.object(music, "served", return_value=version()) as served:
            with mock.patch.object(music, "_open", settings(explicit_null)):
                music.verify_followups("staging", SHA, "music staging run 42")
                served.assert_called_once_with("staging", music.FOLLOWUPS_CONFIG)
                with self.assertRaises(music.Refused):
                    music.verify_followups("staging", "b" * 40, "music staging run 42")
            with mock.patch.object(music, "_open", settings(explicit_null | {"observability": disabled})):
                music.verify_followups("staging", SHA, "music staging run 42")
            for unsafe in (
                None, general, explicit_null | {"observability": False},
                explicit_null | {"observability": {"enabled": True}},
                explicit_null | {"observability": {"enabled": False, "logs": {"enabled": True}}},
                explicit_null | {"observability": {"enabled": False, "traces": {"enabled": True}}},
                explicit_null | {"observability": {"enabled": False, "logs": {"enabled": False, "destinations": ["export"]}}},
                explicit_null | {"logpush": True}, explicit_null | {"tail_consumers": [{"service": "tail"}]},
            ):
                with self.subTest(settings=unsafe), mock.patch.object(music, "_open", settings(unsafe)), self.assertRaises(music.Refused):
                    music.verify_followups("staging", SHA, "music staging run 42")
            for unsafe in (
                None, {}, general | {"logpush": True}, general | {"tail_consumers": [{"service": "tail"}]},
                general | {"streaming_tail_consumers": [{"service": "tail"}]},
                general | {"observability": {"enabled": True}},
            ):
                with self.subTest(settings=unsafe), mock.patch.object(music, "_open", settings(explicit_null, unsafe)), self.assertRaises(music.Refused):
                    music.verify_followups("staging", SHA, "music staging run 42")

    def test_production_config_limits_playback_to_one_player(self):
        config = tomllib.loads((HERE.parent / "music.wrangler.toml").read_text())
        production, staging = config["env"]["production"], config["env"]["staging"]
        self.assertEqual(production["name"], "two-music-production")
        self.assertEqual(music.committed_pool(config, "production"), 1)
        self.assertEqual(production["containers"], [staging["containers"][0] | {"max_instances": 1}])
        self.assertEqual(production["services"], [
            {"binding": "TWO_BOT", "service": "two-bot-next-production", "entrypoint": "MusicCallback"},
            {"binding": "DISCORD_FOLLOWUPS", "service": "two-music-followups-production", "entrypoint": "DiscordFollowups"}])
        self.assertFalse(production["workers_dev"])
        self.assertFalse(production["preview_urls"])
        for key in ("durable_objects", "migrations"):
            self.assertEqual(production[key], staging[key])

    def test_release_needed_ships_changed_inputs_and_never_regresses(self):
        old, newer = "b" * 40, "c" * 40
        cases = [
            ("first release", None, lambda a, b: False, lambda a, b: True, True),
            ("changed inputs", ("staging", old), lambda a, b: False, lambda a, b: True, True),
            ("unrelated merge", ("staging", old), lambda a, b: False, lambda a, b: False, False),
            ("already uploaded", ("release", SHA), lambda a, b: True, lambda a, b: True, False),
            ("staging is newer", ("release", newer), lambda a, b: True, lambda a, b: True, False),
        ]
        for name, base, ancestor, changed, expected in cases:
            with self.subTest(name):
                self.assertEqual(music.release_needed(base, SHA, ancestor, changed)[0], expected)

    def test_music_changed_ignores_tests_that_do_not_reach_the_image(self):
        with tempfile.TemporaryDirectory() as repo:
            def git(*args):
                return subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.test", *args],
                                      cwd=repo, check=True, capture_output=True, text=True).stdout.strip()

            def commit(files):
                for name, text in files.items():
                    path = Path(repo, name)
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_text(text)
                git("add", "-A")
                git("commit", "-qm", "merge")
                return git("rev-parse", "HEAD")

            git("init", "-qb", "main")
            old = commit({"crates/core/src/lib.rs": "a", "crates/core/tests/it.rs": "a"})
            self.addCleanup(os.chdir, os.getcwd())
            os.chdir(repo)
            for name, files, expected in (
                ("tests", {"crates/core/tests/it.rs": "b", "crates/music-worker/tests/data/new.json": "b"}, False),
                ("the embedded test tone", {"crates/music-audio/tests/fixtures/tone-44100.flac": "b"}, True),
                ("a unit test file", {"crates/core/src/lib_tests.rs": "b"}, True),
                ("tests and source", {"crates/core/tests/it.rs": "b", "crates/core/src/lib.rs": "b"}, True),
            ):
                with self.subTest(name):
                    git("reset", "-q", "--hard", old)
                    self.assertIs(music.music_changed(old, commit(files)), expected)
            git("reset", "-q", "--hard", old)
            git("mv", "crates/core/src/lib.rs", "crates/core/tests/lib.rs")
            git("commit", "-qm", "merge")
            self.assertIs(music.music_changed(old, git("rev-parse", "HEAD")), True, "source moved into tests")
            self.assertIs(music.music_changed("0" * 40, old), True, "an unreadable comparison releases")

    def test_tests_that_the_music_image_embeds_stay_release_inputs(self):
        root = HERE.parents[1]
        crates = [root / item for item in music.RELEASE_INPUTS if item.startswith("crates/")]
        for source in (path for crate in crates for path in (crate / "src").rglob("*.rs")):
            text = source.read_text().split("#[cfg(test)]")[0]
            if "tests" in source.stem or "tests" in source.parts:
                continue
            for target in re.findall(r'(?:include\w*!\(|#\[path = )"([^"]*tests/[^"]*)"', text):
                relative = Path(os.path.normpath(source.parent / target)).relative_to(root).as_posix()
                excluded = [item for item in music.RELEASE_TESTS if relative.startswith(item.removeprefix(":(exclude)"))]
                self.assertEqual(excluded, [], f"{source} embeds {relative}")

    def test_a_release_run_proves_its_own_staging_upload_and_later_ones(self):
        release = run(display_title=f"music release {SHA}", status="in_progress", conclusion=None)
        music.require_run(release, "staging", "42", SHA, REPO, current=True)
        with self.assertRaises(music.Refused):
            music.require_run(release, "staging", "42", SHA, REPO)
        with self.assertRaises(music.Refused):
            music.require_run(run(), "staging", "42", SHA, REPO, current=True)
        finished = run(display_title=f"music release {SHA}")
        music.require_run(finished, "staging", "42", SHA, REPO)
        music.require_run(finished, "production", "42", SHA, REPO)
        with self.assertRaises(music.Refused):
            music.require_run(finished, "drain", "42", SHA, REPO)

    def test_the_last_staging_upload_is_the_newest_first_attempt(self):
        def runs(*rows):
            out = {"workflow_runs": [{"display_title": title, "created_at": at, "run_attempt": attempt} for title, at, attempt in rows]}
            return mock.Mock(stdout=json.dumps(out))
        with mock.patch.object(music.subprocess, "run", return_value=runs(
                (f"music staging {'1' * 40}", "2026-12-07T05:00:00Z", 1),
                (f"music release {'2' * 40}", "2026-12-08T04:00:00Z", 1),
                (f"music production {SHA}", "2026-12-08T05:00:00Z", 1),
                (f"music staging {'3' * 40}", "2026-12-08T06:00:00Z", 2))):
            self.assertEqual(music.last_staging_upload(REPO), ("release", "2" * 40))
        with mock.patch.object(music.subprocess, "run", return_value=runs((f"music drain {SHA}", "2026-12-08T05:00:00Z", 1))):
            self.assertIsNone(music.last_staging_upload(REPO))

    def test_release_inputs_cover_what_the_worker_and_image_build_from(self):
        root = HERE.parents[1]

        def covered(path):
            relative = path.relative_to(root).as_posix()
            return any(relative == item or (item.endswith("/") and relative.startswith(item)) for item in music.RELEASE_INPUTS)

        pending = [*(root / "wrangler/src/music").glob("*.ts"), root / "wrangler/src/music/index.ts"]
        seen = set()
        while pending:
            source = pending.pop()
            if source in seen:
                continue
            seen.add(source)
            self.assertTrue(covered(source), f"{source} is imported by the Music Worker but is not a release input")
            for target in re.findall(r'from "(\.[^"]+)"', source.read_text()):
                pending.append((source.parent / target).resolve())
        pending, crates = [root / "crates/music-worker"], set()
        while pending:
            crate = pending.pop()
            if crate in crates:
                continue
            crates.add(crate)
            self.assertTrue(covered(crate / "Cargo.toml"), f"{crate} builds into the Music image but is not a release input")
            manifest = tomllib.loads((crate / "Cargo.toml").read_text())
            for table in ("dependencies", "build-dependencies"):
                for dependency in manifest.get(table, {}).values():
                    if isinstance(dependency, dict) and "path" in dependency:
                        pending.append((crate / dependency["path"]).resolve())


LEGACY = "4afd3763d0d25c3b2211f582d7b1085f27b0febd"
DRAINED = "22222222-2222-4333-8444-555555555555"
OTHER = "33333333-2222-4333-8444-555555555555"
DRAIN = "music drain run 77"
NOW = 1_800_000_000


def live_version(version_id=VERSION, sha=LEGACY, message="music production run 42", size="1", **resources):
    bindings = [pool(size), {"name": "MUSIC_BOT", "type": "durable_object_namespace", "class_name": "MusicBot", "namespace_id": NS},
                {"name": "MUSIC_BOT_TOKEN_1", "type": "secret_text"}, {"name": "TWO_BOT", "type": "service", "service": "two-bot-next-production"}]
    return {"id": version_id, "annotations": {"workers/tag": sha, "workers/message": message},
            "resources": {"bindings": bindings, "script": {"etag": "e" * 64}, "script_runtime": {"compatibility_date": "2026-09-29"}} | resources}


class Cloudflare:
    """Production's versions behind the real endpoints. A settings patch copies the latest upload, as Cloudflare documents."""

    def __init__(self, *versions, serves=None):
        self.versions = list(versions or [live_version()])
        self.serves = serves or self.versions[0]["id"]
        self.split = self.lost = False
        self.unread = None
        self.calls = []
        self.patched = lambda version: version
        self.now, self.takes = NOW, 0

    def open(self, request):
        self.now += self.takes
        method, path = request.get_method(), request.full_url.split(f"/accounts/{ACCOUNT_ID}/workers/scripts/two-music-production")[1]
        self.calls.append((method, path))
        if self.unread is not None and method == "GET":
            raise reply(self.unread)
        if method == "PATCH":
            return self.patch(request)
        if path == "/deployments":
            versions = [{"version_id": self.serves, "percentage": 50 if self.split else 100}]
            return reply({"success": True, "errors": [], "result": {"deployments": [{"versions": versions}, {"versions": "older"}]}})
        if path == "/versions?per_page=1":
            return reply({"success": True, "errors": [], "result": {"items": [{"id": self.versions[0]["id"]}]}})
        (version,) = [v for v in self.versions if path == f"/versions/{v['id']}"]
        return reply({"success": True, "errors": [], "result": version})

    def patch(self, request):
        head = f"Content-Type: {request.get_header('Content-type')}\r\n\r\n".encode()
        (part,) = email.message_from_bytes(head + request.data).get_payload()
        assert part.get_param("name", header="content-disposition") == "settings"
        self.sent = json.loads(part.get_payload())
        latest = self.versions[0]
        old = {b["name"]: b for b in latest["resources"]["bindings"]}
        bindings = [old[b["name"]] if b["type"] == "inherit" else b for b in self.sent["bindings"]]
        self.versions.insert(0, self.patched({"id": DRAINED, "annotations": self.sent["annotations"],
                                              "resources": latest["resources"] | {"bindings": bindings}}))
        self.serves = self.versions[0]["id"]
        if self.lost:
            raise TimeoutError
        return reply({"success": True, "errors": [], "result": {"bindings": bindings}})


ACCOUNT_ID = "c" * 32


class Production(unittest.TestCase):
    """What production serves, and the drain, against a stand-in Cloudflare and GitHub."""

    def call(self, cloudflare, *argv, uploader=None, **env):
        output = io.StringIO()
        title = uploader or {"display_title": f"music release {LEGACY}"}
        env = {"CLOUDFLARE_ACCOUNT_ID": ACCOUNT_ID, "CLOUDFLARE_API_TOKEN": "t" * 40, "PRODUCTION_PROBE_CLOUDFLARE_API_TOKEN": "p" * 40} | env
        self.commands = []

        def gh(command, **_):
            self.commands.append(command)
            cloudflare.now += cloudflare.takes
            return mock.Mock(stdout=json.dumps(run(**title)))
        with (mock.patch.dict("os.environ", env, clear=True), mock.patch.object(music, "_open", cloudflare.open),
              mock.patch.object(music.subprocess, "run", gh), mock.patch.object(music.time, "sleep"),
              mock.patch.object(music.time, "time", lambda: cloudflare.now), contextlib.redirect_stdout(output)):
            code = music.main([*argv, "--repo", REPO])
        return code, output.getvalue()

    def drain(self, cloudflare, sha=LEGACY, version_id=VERSION, expires=NOW + 60, **options):
        expiry = [] if expires is None else [f"--expires={expires}"]
        return self.call(cloudflare, "drain", "--sha", sha, "--version", version_id, "--run", DRAIN, *expiry, **options)

    def refused(self, cloudflare, reason, **options):
        code, output = self.drain(cloudflare, **options)
        self.assertEqual(code, 1, output)
        self.assertRegex(output, reason)

    def test_a_drain_changes_only_the_pool_of_the_legacy_version_that_is_live(self):
        cloudflare = Cloudflare()
        code, output = self.drain(cloudflare)
        self.assertEqual(code, 0, output)
        self.assertEqual([call for call in cloudflare.calls if call[0] != "GET"], [("PATCH", "/settings")])
        self.assertEqual(cloudflare.sent["bindings"], [{"type": "inherit", "name": name} for name in ("MUSIC_BOT", "MUSIC_BOT_TOKEN_1", "TWO_BOT")]
                         + [pool("0")])
        self.assertEqual(set(cloudflare.sent), {"bindings", "annotations"}, "no code, image, migration or other setting is sent")
        self.assertEqual(cloudflare.sent["annotations"], {"workers/tag": LEGACY, "workers/message": DRAIN})
        # The only command is GitHub's record of the run that uploaded the version: no Wrangler, no build and no CI result.
        self.assertEqual(self.commands, [["gh", "api", f"repos/{REPO}/actions/runs/42/attempts/1"]])

    def test_a_version_that_moved_or_is_unknown_is_never_patched(self):
        newer = live_version(OTHER, SHA, "music production run 43")
        cases = {
            "a later release is live": (Cloudflare(newer, live_version()), "not the approved", {}),
            "the same commit was uploaded again": (Cloudflare(live_version(OTHER), live_version()), "not the approved", {}),
            "a newer upload is not served": (Cloudflare(newer, live_version(), serves=VERSION), "would ship it", {}),
            "another commit was approved": (Cloudflare(), "not tagged", {"sha": SHA}),
            "nobody can name the uploader": (Cloudflare(live_version(message="edited by hand")), "not uploaded by", {}),
            "the uploader was not a production run": (Cloudflare(), "is not a finished production deploy",
                                                      {"uploader": {"display_title": f"music staging {LEGACY}"}}),
            "its code is unreadable": (Cloudflare(live_version(script={})), "what code and bindings", {}),
            "its bindings are unreadable": (Cloudflare(live_version(bindings=None)), "what code and bindings", {}),
        }
        split, unread = Cloudflare(), Cloudflare()
        split.split, unread.unread = True, 403
        cases |= {"two versions share the traffic": (split, "100%", {}), "Cloudflare cannot be read": (unread, "HTTP 403", {})}
        for name, (cloudflare, reason, options) in cases.items():
            with self.subTest(name):
                self.refused(cloudflare, reason, **options)
                self.assertNotIn("PATCH", [method for method, _ in cloudflare.calls])

    def test_an_approval_that_expires_while_the_drain_reads_changes_nothing(self):
        """Three Cloudflare reads and one of GitHub come first. Each takes ten seconds here, so the patch is due at 40."""
        reads = ["/deployments", f"/versions/{VERSION}", "/versions?per_page=1"]
        for left in (-1, 0, 1, 10, 39, 40):
            cloudflare = Cloudflare()
            cloudflare.takes = 10
            with self.subTest(left=left):
                self.refused(cloudflare, "the approval expired", expires=NOW + left)
                self.assertEqual(cloudflare.calls, [("GET", path) for path in reads], "no patch, and no readback of one")
                self.assertEqual((cloudflare.now, cloudflare.serves), (NOW + 40, VERSION))
        cloudflare = Cloudflare()
        cloudflare.takes = 10
        code, output = self.drain(cloudflare, expires=NOW + 41)
        self.assertEqual(code, 0, output)
        self.assertEqual(cloudflare.calls, [*(("GET", path) for path in reads), ("PATCH", "/settings"),
                                            ("GET", "/deployments"), ("GET", f"/versions/{DRAINED}")], "one patch, then its readback")
        self.assertIn(f"production serves {DRAINED}", output)

    def test_a_drain_without_a_readable_expiry_reads_and_changes_nothing(self):
        for expires in (None, "", " ", "0", "-1", "soon", "nan", "inf", "1e10", f"{NOW + 60}.5", f" {NOW + 60}", f"{NOW + 60}\n", f"+{NOW + 60}",
                        f"0{NOW + 60}", f"{(NOW + 60) * 1000}", "1_800_000_060", "2027-01-15T08:01:00Z", "\u0661\u0668" + "\u0660" * 8):
            cloudflare = Cloudflare()
            with self.subTest(expires=expires):
                self.refused(cloudflare, "expiry", expires=expires)
                self.assertEqual((cloudflare.calls, self.commands), ([], []))

    def test_a_used_drain_cannot_run_again(self):
        cloudflare = Cloudflare()
        self.assertEqual(self.drain(cloudflare)[0], 0)
        self.refused(cloudflare, "not the approved")
        self.assertEqual(len(cloudflare.versions), 2)

    def test_the_readback_decides_and_not_the_answer_to_the_patch(self):
        cloudflare = Cloudflare()
        cloudflare.lost = True
        code, output = self.drain(cloudflare)
        self.assertEqual((code, "TimeoutError" in output), (0, True), output)
        ignored = Cloudflare()
        ignored.patch = lambda request: reply({"success": True, "errors": [], "result": {}})
        self.refused(ignored, "still serves the approved version undrained")
        denied = Cloudflare()
        denied.patch = lambda request: (_ for _ in ()).throw(reply(403))
        self.refused(denied, r"(?s)HTTP 403.*undrained")

    def test_a_drain_that_changed_anything_else_fails(self):
        def other(**resources):
            return lambda version: version | {"resources": version["resources"] | resources}
        lost = [pool("0")]
        for name, change, reason in (
                ("other code", other(script={"etag": "f" * 64}), "in more than its pool"), ("a lost binding", other(bindings=lost), "more than its pool"),
                ("another runtime", other(script_runtime={"compatibility_date": "2027-01-01"}), "more than its pool"),
                ("a full pool", other(bindings=live_version()["resources"]["bindings"]), "may still be running"),
                ("another upload", lambda version: live_version(OTHER), "may still be running")):
            cloudflare = Cloudflare()
            cloudflare.patched = change
            with self.subTest(name):
                self.refused(cloudflare, reason)

    def baseline(self, cloudflare=None, **options):
        code, output = self.call(cloudflare or Cloudflare(), "baseline", **options)
        return json.loads(output.removeprefix("live=")) if code == 0 else output

    def test_the_baseline_is_what_production_serves_whatever_colour_its_run_has(self):
        """A run whose upload is live can still fail in its report, and a rerun can turn it red or green later."""
        for conclusion in ("success", "failure", "cancelled", "timed_out"):
            uploader = {"display_title": f"music release {LEGACY}", "conclusion": conclusion}
            self.assertEqual(self.baseline(uploader=uploader), {"action": "release", "sha": LEGACY, "version": VERSION}, conclusion)
        self.assertEqual(self.commands, [["gh", "api", f"repos/{REPO}/actions/runs/42/attempts/1"]], "no list of runs is read")
        drained = Cloudflare(live_version(DRAINED, message="music drain run 42", size="0"))
        self.assertEqual(self.baseline(drained, uploader={"display_title": f"music drain {LEGACY}"})["action"], "drain")

    def test_an_unproven_live_state_has_no_baseline(self):
        unread, split = Cloudflare(), Cloudflare()
        unread.unread, split.split = 404, True
        for name, cloudflare, options in (
                ("unreadable", unread, {}), ("split", split, {}), ("no commit", Cloudflare(live_version(sha="")), {}),
                ("no known run", Cloudflare(live_version(message="")), {}), ("no probe token", Cloudflare(), {"PRODUCTION_PROBE_CLOUDFLARE_API_TOKEN": ""}),
                ("a run that still works", Cloudflare(), {"uploader": {"display_title": f"music release {LEGACY}", "status": "in_progress"}})):
            with self.subTest(name):
                self.assertIn("::error::Refusing music baseline", self.baseline(cloudflare, **options))

    def test_a_release_never_goes_back_or_undoes_a_drain(self):
        drained = Cloudflare(live_version(DRAINED, message="music drain run 42", size="0"))
        for name, cloudflare, title, older, code in (("newer", Cloudflare(), "release", False, 0), ("older", Cloudflare(), "release", True, 1),
                                                     ("drained", drained, "drain", False, 1)):
            with self.subTest(name), mock.patch.object(music, "is_ancestor", return_value=older):
                self.assertEqual(self.call(cloudflare, "forward", "--sha", SHA, uploader={"display_title": f"music {title} {LEGACY}"})[0], code)


if __name__ == "__main__":
    unittest.main()
