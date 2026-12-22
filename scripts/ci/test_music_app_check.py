from contextlib import redirect_stderr, redirect_stdout
from email.message import Message
import http.client
import io
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import tomllib
import unittest
from unittest import mock
import urllib.error
import urllib.request
import urllib.response

import yaml

import music_app_check as check
from staging_help_embed_smoke import PRODUCT_APPLICATION_IDS

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = "staging-music-app-check.yml"
PRODUCTION, ONE, TWO, THREE = "1" * 18, "2" * 18, "3" * 18, "4" * 18
TOKENS = {name: f"c3ludGhldGlj.{name}.canary" for name in ("S1", "S2", "S3")}
PAIRS = ("production and S1", "production and S2", "production and S3", "S1 and S2", "S1 and S3", "S2 and S3")
DIFFERENT, MATCH, UNKNOWN = "different", "match", "unknown"


class Broken(io.BytesIO):
    def read(self, *_):
        raise http.client.IncompleteRead(b"canary")


def app(app_id, **more):
    return 200, json.dumps({"id": app_id, "name": "canary", **more}).encode()


APPS = {"S1": app(ONE), "S2": app(TWO), "S3": app(THREE)}


def run(discord=None, production=PRODUCTION, tokens=None):
    """One real run against synthetic Discord answers: its exit code, everything it printed and what Discord received."""
    answers = {f"Bot {TOKENS[name]}": answer for name, answer in (APPS | (discord or {})).items()}
    received = []

    def https_open(_, request):
        received.append((request.get_method(), request.full_url, request.get_header("Authorization"), request.data))
        answer = answers[request.get_header("Authorization")]
        if isinstance(answer, Exception):
            raise answer
        status, body, *location = answer
        headers = Message()
        for value in location:
            headers["Location"] = value
        response = urllib.response.addinfourl(io.BytesIO(body) if isinstance(body, bytes) else body(), headers, request.full_url, status)
        response.msg = "canary"
        return response

    env = {f"MUSIC_STAGING_{name}_TOKEN": token for name, token in (TOKENS | (tokens or {})).items() if token is not None}
    printed = io.StringIO()
    with mock.patch.object(urllib.request.HTTPSHandler, "https_open", https_open), mock.patch.object(check, "PRODUCTION_APP", production), \
            mock.patch.dict("os.environ", env, clear=True), redirect_stdout(printed), redirect_stderr(printed):
        code = check.main()
    return code, printed.getvalue(), received


def lines(*outcomes):
    return "".join(f"{pair}: {outcome}\n" for pair, outcome in zip(PAIRS, outcomes, strict=True))


class MusicAppCheckTests(unittest.TestCase):
    def test_four_different_apps_pass_and_discord_only_gets_one_read_per_token(self):
        code, printed, received = run()
        self.assertEqual((code, printed), (0, lines(*[DIFFERENT] * 6)))
        self.assertEqual(received, [("GET", "https://discord.com/api/v10/applications/@me", f"Bot {token}", None) for token in TOKENS.values()])

    def test_every_shared_app_is_a_match_and_fails(self):
        d, m = DIFFERENT, MATCH
        for name, discord, outcomes in (
            ("S1 is production's app", {"S1": app(PRODUCTION)}, (m, d, d, d, d, d)),
            ("S2 is production's app", {"S2": app(PRODUCTION)}, (d, m, d, d, d, d)),
            ("S3 is production's app", {"S3": app(PRODUCTION)}, (d, d, m, d, d, d)),
            ("S1 and S2 are one app", {"S2": app(ONE)}, (d, d, d, m, d, d)),
            ("S1 and S3 are one app", {"S3": app(ONE)}, (d, d, d, d, m, d)),
            ("S2 and S3 are one app", {"S3": app(TWO)}, (d, d, d, d, d, m)),
            ("S1 and S2 are production's app", {"S1": app(PRODUCTION), "S2": app(PRODUCTION)}, (m, m, d, m, d, d)),
            ("the staging tokens are one app", {"S2": app(ONE), "S3": app(ONE)}, (d, d, d, m, m, m)),
            ("all four are one app", dict.fromkeys(TOKENS, app(PRODUCTION)), (m,) * 6),
        ):
            with self.subTest(name):
                self.assertEqual(run(discord)[:2], (1, lines(*outcomes)))

    def test_an_app_that_discord_does_not_name_is_unknown_and_fails(self):
        whole = app(TWO)[1]
        for name, answer in {
            **{f"HTTP {status}": (status, whole) for status in (201, 204, 400, 401, 403, 404, 429, 500, 502, 503)},
            "a redirect": (302, whole, "https://elsewhere.example/canary"),
            "a permanent redirect to Discord": (308, whole, "https://discord.com/api/v10/users/@me"),
            "no connection": urllib.error.URLError("canary"), "a timeout": TimeoutError("canary"),
            "a dropped connection": http.client.RemoteDisconnected("canary"), "a reply that breaks off": (200, Broken),
            "an error reply that breaks off": (500, Broken),
            "an empty reply": (200, b""), "HTML": (200, b"<html>canary"), "half a reply": (200, whole[:-1]), "two replies": (200, whole * 2),
            "text that is not UTF-8": (200, b"\xff" + whole), "too much text": (200, whole + b" " * 65536), "deep nesting": (200, b"[" * 60000),
            **{f"the JSON {body}": (200, body.encode()) for body in ("null", "[]", "{}", '"canary"', "3", '{"name": "canary"}')},
            "the ID twice": (200, f'{{"id": "{ONE}", "id": "{TWO}"}}'.encode()),
            **{f"the ID {value!r}": app(value) for value in (
                None, True, int(TWO), [TWO], {"id": TWO}, "", "canary", TWO[:16], TWO + "333", "0" + TWO[1:], f" {TWO}", f"{TWO}\n", "٣" * 18)},
        }.items():
            for slot, outcomes in (("S1", (UNKNOWN, DIFFERENT, DIFFERENT, UNKNOWN, UNKNOWN, DIFFERENT)),
                                   ("S2", (DIFFERENT, UNKNOWN, DIFFERENT, UNKNOWN, DIFFERENT, UNKNOWN)),
                                   ("S3", (DIFFERENT, DIFFERENT, UNKNOWN, DIFFERENT, UNKNOWN, UNKNOWN))):
                with self.subTest(name, slot=slot):
                    code, printed, received = run({slot: answer})
                    self.assertEqual((code, printed), (1, lines(*outcomes)))
                    self.assertEqual(len(received), 3, "no retry, and no token follows a redirect")

    def test_two_unknown_apps_never_count_as_a_match_or_as_different(self):
        self.assertEqual(run({"S1": (503, b"canary"), "S2": (503, b"canary")})[:2],
                         (1, lines(UNKNOWN, UNKNOWN, DIFFERENT, UNKNOWN, UNKNOWN, UNKNOWN)))

    def test_a_missing_or_malformed_token_is_unknown_and_never_sent(self):
        for token in (None, "", "disarmed", "canary", "a.b", "a.b.c.d", "a..c", f"Bot {TOKENS['S2']}", f"{TOKENS['S2']}\n", f" {TOKENS['S2']}",
                      f"{TOKENS['S2']}\r\nX: canary", "a.b.é"):
            with self.subTest(token):
                code, printed, received = run(tokens={"S2": token})
                self.assertEqual((code, printed), (1, lines(DIFFERENT, UNKNOWN, DIFFERENT, UNKNOWN, DIFFERENT, UNKNOWN)))
                self.assertEqual([sent for _, _, sent, _ in received], [f"Bot {TOKENS[name]}" for name in ("S1", "S3")])

    def test_without_a_usable_production_id_everything_is_unknown_and_discord_is_not_asked(self):
        for production in ("", "S1", "disarmed", PRODUCTION[:16], PRODUCTION + "111", f"{PRODUCTION}\n", f"{PRODUCTION},{ONE}", int(PRODUCTION), None):
            with self.subTest(production):
                self.assertEqual(run(production=production), (1, lines(*[UNKNOWN] * 6), []))

    def test_the_committed_production_id_is_unset_or_an_id_that_is_not_owens(self):
        self.assertRegex(check.PRODUCTION_APP, r"\A([1-9][0-9]{16,19})?\Z")
        self.assertNotIn(check.PRODUCTION_APP, PRODUCT_APPLICATION_IDS)

    def test_one_production_id_covers_every_player_main_gives_production(self):
        production = tomllib.loads((ROOT / "wrangler/music.wrangler.toml").read_text())["env"]["production"]
        self.assertLessEqual(int(production["vars"]["MUSIC_POOL_SIZE"]), 1, "music_app_check.py compares one production app")


class WorkflowTests(unittest.TestCase):
    def setUp(self):
        self.workflow = yaml.load((ROOT / ".github/workflows" / WORKFLOW).read_text(), Loader=yaml.BaseLoader)
        self.job = self.workflow["jobs"]["compare"]

    def test_only_a_person_can_start_it_and_nothing_can_be_passed_in(self):
        self.assertEqual(self.workflow["on"], {"workflow_dispatch": ""})
        for path in (ROOT / ".github").rglob("*"):
            if path.is_file() and path.name != WORKFLOW:
                self.assertNotIn(b"staging-music-app-check", path.read_bytes(), path)

    def test_it_stays_in_staging_with_three_staging_tokens_and_cannot_skip_to_green(self):
        self.assertEqual(list(self.workflow["jobs"]), ["compare"])
        self.assertEqual((self.workflow["permissions"], self.job["permissions"]), ({}, {"contents": "read"}))
        self.assertEqual(self.job["environment"], {"name": "staging", "deployment": "false"})
        gate, checkout, compare = self.job["steps"]
        for part in (self.job, gate, checkout, compare):
            self.assertFalse({"if", "continue-on-error"} & set(part))
        self.assertRegex(checkout.pop("uses"), r"\Aactions/checkout@[0-9a-f]{40}\Z")
        self.assertEqual(checkout, {"with": {"persist-credentials": "false", "sparse-checkout": "scripts"}})
        names = [f"MUSIC_STAGING_{name}_TOKEN" for name in TOKENS]
        self.assertEqual(compare["env"], {name: f"${{{{ secrets.{name} }}}}" for name in names})
        self.assertNotIn("${{", json.dumps([self.workflow.get("env"), self.job | {"steps": [gate, checkout]}]))

    def test_the_first_step_admits_only_the_first_attempt_from_protected_main(self):
        main = {"GITHUB_REF": "refs/heads/main", "GITHUB_REF_PROTECTED": "true", "GITHUB_RUN_ATTEMPT": "1"}
        for change, admitted in (({}, True), ({"GITHUB_REF": "refs/heads/other"}, False), ({"GITHUB_REF": "refs/tags/main"}, False),
                                 ({"GITHUB_REF": "refs/pull/1/merge"}, False), ({"GITHUB_REF_PROTECTED": "false"}, False),
                                 ({"GITHUB_RUN_ATTEMPT": "2"}, False), (dict.fromkeys(main, ""), False)):
            with self.subTest(change):
                done = subprocess.run(["bash", "-e", "-c", self.job["steps"][0]["run"]], env=main | change, capture_output=True, timeout=30)
                self.assertEqual((done.returncode == 0, done.stdout + done.stderr), (admitted, b""))

    def test_the_last_step_runs_from_its_own_checkout_and_reads_the_staging_tokens(self):
        with tempfile.TemporaryDirectory() as directory:
            shutil.copytree(ROOT / "scripts", Path(directory, "scripts"), ignore=shutil.ignore_patterns("__pycache__"))
            # `disarmed` is never sent, so this needs no network even after an ID is committed.
            done = subprocess.run(["bash", "-e", "-c", self.job["steps"][-1]["run"]], cwd=directory, capture_output=True, text=True, timeout=60,
                                  env={"PATH": "/usr/local/bin:/usr/bin:/bin", **dict.fromkeys(self.job["steps"][-1]["env"], "disarmed")})
        self.assertEqual((done.returncode, done.stdout, done.stderr), (1, lines(*[UNKNOWN] * 6), ""))


if __name__ == "__main__":
    unittest.main()
