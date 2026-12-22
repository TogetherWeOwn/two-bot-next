from contextlib import redirect_stderr, redirect_stdout
import http.client
import io
import json
from pathlib import Path
import shutil
import ssl
import subprocess
import tempfile
import tomllib
import unittest
from unittest import mock

import yaml

import music_app_check as check
from staging_help_embed_smoke import PRODUCT_APPLICATION_IDS

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = "staging-music-app-check.yml"
PRODUCTION, ONE, TWO, THREE = "1" * 18, "2" * 18, "3" * 18, "4" * 18
TOKENS = {name: f"c3ludGhldGlj.{name}.canary" for name in ("S1", "S2", "S3")}
PAIRS = ("production and S1", "production and S2", "production and S3", "S1 and S2", "S1 and S3", "S2 and S3")
DIFFERENT, MATCH, UNKNOWN = "different", "match", "unknown"


# The outcomes when only this app is unknown and the other three are different.
WITHOUT = {"S1": (UNKNOWN, DIFFERENT, DIFFERENT, UNKNOWN, UNKNOWN, DIFFERENT),
           "S2": (DIFFERENT, UNKNOWN, DIFFERENT, UNKNOWN, DIFFERENT, UNKNOWN),
           "S3": (DIFFERENT, DIFFERENT, UNKNOWN, DIFFERENT, UNKNOWN, UNKNOWN)}


def reply(body, *fields, status=200):
    """A whole HTTP reply as bytes. It declares its true length unless `fields` replaces the headers."""
    fields = fields or (f"Content-Length: {len(body)}",)
    return "\r\n".join((f"HTTP/1.1 {status} canary", *fields, "", "")).encode() + body


def chunked(body, size=16, end=b"0\r\n\r\n", fields=("Transfer-Encoding: chunked",)):
    pieces = (body[at:at + size] for at in range(0, len(body), size))
    return reply(b"".join(b"%x\r\n%b\r\n" % (len(piece), piece) for piece in pieces) + end, *fields)


def named(app_id):
    return json.dumps({"id": app_id, "name": "canary"}).encode()


def app(app_id):
    return reply(named(app_id))


APPS = {"S1": app(ONE), "S2": app(TWO), "S3": app(THREE)}


class Stream(io.RawIOBase):
    """A reply that arrives in small pieces, then ends or fails."""

    def __init__(self, data, failure):
        self.data, self.failure = data, failure

    def readable(self):
        return True

    def readinto(self, buffer):
        size = min(len(buffer), len(self.data), 1000)
        if not size and self.failure:
            raise self.failure
        buffer[:size], self.data = self.data[:size], self.data[size:]
        return size


class Wire:
    """The socket of one connection to a synthetic Discord. As with a real one, closing it leaves the reply readable."""

    def __init__(self, host, answers, received):
        self.host, self.answers, self.received = host, answers, received

    def sendall(self, data):
        head, body = data.split(b"\r\n\r\n", 1)
        request, *fields = head.decode().split("\r\n")
        sent = dict(field.split(": ", 1) for field in fields)["Authorization"]
        self.received.append((self.host, request, sent, body))
        answer = self.answers[sent]
        self.data, self.failure = answer if isinstance(answer, tuple) else (answer, None)
        if not self.data and self.failure:
            raise self.failure

    def makefile(self, _):
        return io.BufferedReader(Stream(self.data, self.failure))

    def close(self):
        pass


def run(discord=None, production=PRODUCTION, tokens=None):
    """One real run against synthetic Discord answers: its exit code, everything it printed and what Discord received.

    Only the connection is replaced, so the script sends each request and reads each answer as it would with Discord.
    """
    answers = {f"Bot {TOKENS[name]}": answer for name, answer in (APPS | (discord or {})).items()}
    received = []

    def connect(connection):
        connection.sock = Wire(connection.host, answers, received)

    env = {f"MUSIC_STAGING_{name}_TOKEN": token for name, token in (TOKENS | (tokens or {})).items() if token is not None}
    printed = io.StringIO()
    # Loading the system's certificates takes most of a run, and nothing here uses TLS.
    with mock.patch.object(http.client.HTTPSConnection, "connect", connect), mock.patch.object(ssl.SSLContext, "load_default_certs"), \
            mock.patch.object(check, "PRODUCTION_APP", production), mock.patch.dict("os.environ", env, clear=True), \
            redirect_stdout(printed), redirect_stderr(printed):
        code = check.main()
    return code, printed.getvalue(), received


def lines(*outcomes):
    return "".join(f"{pair}: {outcome}\n" for pair, outcome in zip(PAIRS, outcomes, strict=True))


class MusicAppCheckTests(unittest.TestCase):
    def test_four_different_apps_pass_and_discord_only_gets_one_read_per_token(self):
        code, printed, received = run()
        self.assertEqual((code, printed), (0, lines(*[DIFFERENT] * 6)))
        self.assertEqual(received, [("discord.com", "GET /api/v10/applications/@me HTTP/1.1", f"Bot {token}", b"") for token in TOKENS.values()])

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

    def test_a_whole_reply_counts_however_discord_frames_it(self):
        whole = named(ONE)
        length, padded = f"Content-Length: {len(whole)}", whole + b" " * (65536 - len(whole))
        for name, answer in {
            "one chunk": chunked(whole, 1000), "one byte per chunk": chunked(whole, 1), "a chunked end with a trailer": chunked(whole, end=b"0\r\nX: canary\r\n\r\n"),
            "HTTP/1.0": app(ONE).replace(b"HTTP/1.1", b"HTTP/1.0"),
            "lower case headers": app(ONE).replace(b"Content-Length", b"content-length"),
            "ordinary headers": reply(whole, "Content-Type: application/json", length, "Set-Cookie: a=canary; Path=/; HttpOnly", "X-Empty:", "X-Tab:\ta\tb",
                                      'Report-To: {"endpoints":[{"url":"https://elsewhere.example/a?s=%2B"}]}', "X-Accent: é"),
            "spaces around the length": reply(whole, f"Content-Length: \t {len(whole)} \t"), "a zero before the length": reply(whole, f"Content-Length: 0{len(whole)}"),
            "many headers": reply(whole, *["X: canary"] * 98, length),
            "the largest reply": reply(padded), "the largest reply in chunks": chunked(padded, 5000),
        }.items():
            with self.subTest(name):
                self.assertEqual(run({"S1": answer})[:2], (0, lines(*[DIFFERENT] * 6)))
                self.assertEqual(run({"S1": answer}, production=ONE)[:2], (1, lines(MATCH, *[DIFFERENT] * 5)))

    def test_a_reply_cut_at_any_byte_is_unknown_even_when_its_json_is_whole(self):
        for name, answer in {"declared length": app(ONE), "longer declared length": reply(named(ONE) + b"\n"), "chunks": chunked(named(ONE)),
                             "chunks with a trailer": chunked(named(ONE), end=b"0\r\nX: canary\r\n\r\n")}.items():
            self.assertEqual(run({"S1": answer})[0], 0, name)
            for cut in range(len(answer)):
                with self.subTest(name, missing=len(answer) - cut):
                    self.assertEqual(run({"S1": answer[:cut]})[:2], (1, lines(*WITHOUT["S1"])))

    def test_a_reply_whose_headers_disagree_about_its_end_is_unknown_even_when_its_json_is_whole(self):
        whole = named(ONE)
        length, wrong, chunks, gzip = f"Content-Length: {len(whole)}", "Content-Length: 999", "Transfer-Encoding: chunked", "Transfer-Encoding: gzip"
        # A line that is not a header must not hide the headers below it, as it does in http.client.
        in_chunks = ((chunks, wrong), (wrong, chunks), (chunks, length), (length, chunks), (chunks, length, length), (chunks, "content-length: 0"),
                     (chunks, "Content-Length:"), (chunks, chunks), (chunks, gzip), (gzip, chunks), (chunks, "canary", wrong), (chunks, "Content-Length : 999"))
        with_length = ((length, length), (length, wrong), (wrong, length), (length, gzip), (length, "Transfer-Encoding: gzip, chunked"),
                       (length, "Transfer-Encoding:"), (length, "canary", wrong), (length, "Content-Length : 999"))
        for fields, answer in [(fields, chunked(whole, fields=fields)) for fields in in_chunks] + [(fields, reply(whole, *fields)) for fields in with_length]:
            for slot, outcomes in WITHOUT.items():
                with self.subTest(fields, slot=slot):
                    self.assertEqual(run({slot: answer})[:2], (1, lines(*outcomes)))

    def test_a_lone_cr_or_lf_never_hides_or_makes_up_a_header(self):
        whole = named(ONE)
        length, wrong, chunks = f"Content-Length: {len(whole)}", "Content-Length: 999", "Transfer-Encoding: chunked"
        in_chunks = ((chunks, "X: a\r", wrong), (chunks, "\r", wrong), (chunks, f"X: a\r{wrong}"), (chunks, "X: a\r"), (f"{chunks}\r",), (f"X: a\r{chunks}",), (f"X: a\n{chunks}",))
        with_length = ((length, "X: a\r", length), (length, "X: a\r", wrong), (length, "X: a\r", chunks), (length, "\r", wrong), (length, "From a", "\r", wrong),
                       (length, f"X: a\r{wrong}"), (length, "X: a\r"), (length, "\r"), (f"{length}\r",), (f"\r{length}",), (f"X: a\r{length}",), (f"X: a\n{length}",))
        for fields, answer in [(fields, chunked(whole, fields=fields)) for fields in in_chunks] + [(fields, reply(whole, *fields)) for fields in with_length]:
            for slot, outcomes in WITHOUT.items():
                with self.subTest(fields, slot=slot):
                    self.assertEqual(run({slot: answer})[:2], (1, lines(*outcomes)))

    def test_a_reply_that_is_not_exact_http_is_unknown_even_when_its_json_is_whole(self):
        whole = named(ONE)
        length, chunks = f"Content-Length: {len(whole)}", "Transfer-Encoding: chunked"
        for name, answer in {
            **{f"the header lines {fields}": reply(whole, *fields)
               for line in ("From a", "canary", " folded", "\tfolded", ": a", "X : a", "X\x0b: a", "X: \x00", "X: \x0b", "X: \x7f", "é: a")
               for fields in ((line, length), (length, line))},
            **{f"the status line {line}": app(ONE).replace(b"HTTP/1.1 200 canary", line)
               for line in (b"", b"HTTP/1. 200 a", b"HTTP/1.19 200 a", b"HTTP/2 200 a", b" HTTP/1.1 200 a", b"HTTP/1.1  200 a", b"HTTP/1.1 0200 a", b"HTTP/1.1 200a", b"HTTP/1.1 200 a\rb")},
            **{f"{line} below the chunks": chunked(whole, end=b"0\r\n%b\r\n\r\n" % line) for line in (length.encode(), chunks.encode(), b"canary", b" folded", b"X: a\r", b"X: a\rb")},
            **{f"chunks sent as {value}": chunked(whole, fields=(f"Transfer-Encoding: {value}",)) for value in ("", "gzip", "gzip, chunked", "chunked, chunked", "xchunked")},
            **{f"the chunk extension {extension} on the {place} chunk": answer
               for extension in (b";", b";a", b";a=b", b';a="b"', b';a="b', b';a="b\\"', b";a=", b";=b", b" ;a", b"; a", b";a\r", b" ", b"\t")
               for place, answer in (("data", reply(b"%x%b\r\n%b\r\n0\r\n\r\n" % (len(whole), extension, whole), chunks)), ("last", chunked(whole, end=b"0%b\r\n\r\n" % extension)))},
            "a status line that ends in LF": app(ONE).replace(b"canary\r\n", b"canary\n"), "headers that end in LF": app(ONE).replace(b"\r\n\r\n", b"\r\n\n"),
            "chunks in HTTP/1.0": chunked(whole).replace(b"HTTP/1.1", b"HTTP/1.0"),
            "too many headers": reply(whole, *["X: canary"] * 99, length), "a header that is too long": reply(whole, "X: " + "a" * 65536, length),
        }.items():
            with self.subTest(name):
                self.assertEqual(run({"S1": answer})[:2], (1, lines(*WITHOUT["S1"])))

    def test_a_chunk_that_does_not_fit_its_size_is_unknown_even_when_its_json_is_whole(self):
        whole = named(ONE)
        size = b"%x" % len(whole)
        for first, after in ((size, b"!!"), (size, b""), (size, b"\n"), (size, b"\n\r"), (b"+" + size, b"\r\n"), (b"0x" + size, b"\r\n"), (b" " + size, b"\r\n"),
                             (b"%x" % (len(whole) + 2), b"\r\n"), (b"%x" % (len(whole) - 1), b"\r\n"), (b"-1", b"\r\n"), (b"", b"\r\n")):
            with self.subTest(first, after=after):
                self.assertEqual(run({"S1": reply(first + b"\r\n" + whole + after + b"0\r\n\r\n", "Transfer-Encoding: chunked")})[:2], (1, lines(*WITHOUT["S1"])))

    def test_a_cut_reply_never_hides_or_shows_a_shared_app(self):
        for app_id in (PRODUCTION, TWO):
            for answer in (reply(named(app_id) + b"\n"), chunked(named(app_id))):
                with self.subTest(app_id, answer=answer):
                    self.assertIn("match", run({"S1": answer})[1])
                    self.assertEqual(run({"S1": answer[:-1]})[:2], (1, lines(*WITHOUT["S1"])))

    def test_an_app_that_discord_does_not_name_is_unknown_and_fails(self):
        whole, reset = named(TWO), ConnectionResetError("canary")
        length = f"Content-Length: {len(whole)}"
        for name, answer in {
            **{f"HTTP {status}": reply(whole, status=status) for status in (201, 204, 400, 401, 403, 404, 429, 500, 502, 503)},
            "a redirect": reply(whole, length, "Location: https://elsewhere.example/canary", status=302),
            "a permanent redirect to Discord": reply(whole, length, "Location: https://discord.com/api/v10/users/@me", status=308),
            "no connection": (b"", OSError("canary")), "a timeout": (b"", TimeoutError("canary")), "a bad certificate": (b"", ssl.SSLError("canary")),
            "a closed connection": b"", "a reset before the length is reached": (reply(whole, f"Content-Length: {len(whole) + 1}"), reset),
            "a timeout before the last chunk": (chunked(whole, end=b""), TimeoutError("canary")), "an error reply that breaks off": (reply(whole, "Content-Length: 999", status=500), reset),
            "no length and no chunks": reply(whole, "X: canary"), "a length that cuts the JSON": reply(whole, f"Content-Length: {len(whole) - 1}"),
            **{f"the length {value}": reply(whole, f"Content-Length: {value}") for value in ("", "canary", "-1", f"+{len(whole)}", f"{len(whole)}, {len(whole)}")},
            "two lengths": reply(whole, length, "Content-Length: 999"), "an unknown encoding": reply(whole, "Transfer-Encoding: gzip, chunked"),
            "a chunk size that is not a number": reply(b"canary\r\n" + whole, "Transfer-Encoding: chunked"),
            "a chunk that is longer than its size": reply(b"%x\r\n%b  canary\r\n0\r\n\r\n" % (len(whole), whole), "Transfer-Encoding: chunked"),
            "not HTTP": b"canary", "an empty reply": reply(b""), "HTML": reply(b"<html>canary"), "half the JSON": reply(whole[:-1]), "two replies": reply(whole * 2),
            "text that is not UTF-8": reply(b"\xff" + whole), "one byte too much": reply(whole + b" " * (65537 - len(whole))), "too much text": reply(whole + b" " * 65536), "too much text in chunks": chunked(whole + b" " * 65536, 5000),
            "a long header after the last chunk but no end": chunked(whole, end=b"0\r\n" + b"X" * 65536 + b"\r\n"),
            "deep nesting": reply(b"[" * 60000),
            **{f"the JSON {body}": reply(body.encode()) for body in ("null", "[]", "{}", '"canary"', "3", '{"name": "canary"}')},
            "the ID twice": reply(f'{{"id": "{ONE}", "id": "{TWO}"}}'.encode()),
            **{f"the ID {value!r}": app(value) for value in (
                None, True, int(TWO), [TWO], {"id": TWO}, "", "canary", TWO[:16], TWO + "333", str(2 ** 64), "9" * 20, "0" + TWO[1:], f" {TWO}", f"{TWO}\n", "٣" * 18)},
        }.items():
            for slot, outcomes in WITHOUT.items():
                with self.subTest(name, slot=slot):
                    code, printed, received = run({slot: answer})
                    self.assertEqual((code, printed), (1, lines(*outcomes)))
                    self.assertEqual(len(received), 3, "no retry, and no token follows a redirect")

    def test_two_unknown_apps_never_count_as_a_match_or_as_different(self):
        for one, two in ((reply(b"canary", status=503), app(TWO)[:-1]), (app(str(2 ** 64)), app(str(2 ** 64))), (app(str(2 ** 64)), app(str(2 ** 64 + 1)))):
            with self.subTest(one, two=two):
                self.assertEqual(run({"S1": one, "S2": two})[:2], (1, lines(UNKNOWN, UNKNOWN, DIFFERENT, UNKNOWN, UNKNOWN, UNKNOWN)))

    def test_the_largest_64_bit_id_still_counts(self):
        largest, next_largest = str(2 ** 64 - 1), str(2 ** 64 - 2)
        for place, slot in enumerate(TOKENS):
            for frame in (reply, chunked):
                with self.subTest(slot, frame=frame.__name__):
                    self.assertEqual(run({slot: frame(named(largest))}, production=next_largest)[:2], (0, lines(*[DIFFERENT] * 6)))
                    self.assertEqual(run({slot: frame(named(largest))}, production=largest)[:2], (1, lines(*[MATCH if at == place else DIFFERENT for at in range(6)])))

    def test_a_missing_or_malformed_token_is_unknown_and_never_sent(self):
        for token in (None, "", "disarmed", "canary", "a.b", "a.b.c.d", "a..c", f"Bot {TOKENS['S2']}", f"{TOKENS['S2']}\n", f" {TOKENS['S2']}",
                      f"{TOKENS['S2']}\r\nX: canary", "a.b.é"):
            with self.subTest(token):
                code, printed, received = run(tokens={"S2": token})
                self.assertEqual((code, printed), (1, lines(*WITHOUT["S2"])))
                self.assertEqual([sent for _, _, sent, _ in received], [f"Bot {TOKENS[name]}" for name in ("S1", "S3")])

    def test_without_a_usable_production_id_everything_is_unknown_and_discord_is_not_asked(self):
        for production in ("", "S1", "disarmed", PRODUCTION[:16], PRODUCTION + "111", str(2 ** 64), "9" * 20, f"{PRODUCTION}\n", f"{PRODUCTION},{ONE}", int(PRODUCTION), None):
            with self.subTest(production):
                self.assertEqual(run(production=production), (1, lines(*[UNKNOWN] * 6), []))

    def test_the_committed_production_id_is_unset_or_an_id_that_is_not_owens(self):
        self.assertRegex(check.PRODUCTION_APP, r"\A([1-9][0-9]{16,19})?\Z")
        self.assertLess(int(check.PRODUCTION_APP or 0), 2 ** 64)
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
