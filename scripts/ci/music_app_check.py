#!/usr/bin/env python3
"""Compare the Discord apps of the three Music staging tokens with production's app and with each other.

Discord says which app a token belongs to. That takes one GET per token, which opens no session and changes nothing.
Run logs are public, so the output is six fixed lines that end in `match`, `different` or `unknown`. No ID, token,
status or reply is ever printed. Exit 0 needs six times `different`. It does not show that any player exited.
"""
from contextlib import suppress
from itertools import combinations
import os
from pathlib import Path
import re
import sys
import urllib.error
import urllib.request

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from script_intake import decode_json, no_redirect_opener, read_with_overflow

# The ID of the Discord app that Music production plays as, which is not Owen's. Empty turns the check off.
# Set it only in a reviewed pull request, to the ID that Discord returned for the token production uses. The holder of
# that token reads it and a second person confirms it, because a wrong ID here would show up as `different`.
PRODUCTION_APP = ""
STAGING = ("S1", "S2", "S3")
ID = re.compile(r"[1-9][0-9]{16,19}")
TOKEN = re.compile(r"[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+){2}")
READ_LIMIT = 65536
FRAMING = ("content-length", "transfer-encoding")
CHUNK = re.compile(rb"([0-9A-Fa-f]+)(?:;.*)?\r\n")


def app_id(value):
    return value if isinstance(value, str) and ID.fullmatch(value) else None


def whole_body(response):
    """The body of `response`, or None unless exactly one header says where it ends and it ends there.

    http.client does not check that. It returns a short body, ignores a length beside chunks, drops all headers below a
    broken line and accepts chunks with a wrong or missing end, each without an error.
    """
    if response.headers.defects:
        return None
    framing = [(name.lower(), value.lower()) for name, value in response.headers.items() if name.lower() in FRAMING]
    if framing != [("transfer-encoding", "chunked")]:
        body = read_with_overflow(response, READ_LIMIT)
        return body if framing == [("content-length", str(len(body)))] and len(body) <= READ_LIMIT else None
    body = b""
    while start := CHUNK.fullmatch(response.fp.readline(READ_LIMIT)):
        size = int(start[1], 16)
        if not size:
            # More headers can follow the last chunk. Only an empty line ends the reply.
            while (line := response.fp.readline(READ_LIMIT)) != b"\r\n":
                if not line.endswith(b"\r\n"):
                    return None
            return body
        if len(body) + size > READ_LIMIT:
            return None
        chunk = response.fp.read(size + 2)
        if chunk[size:] != b"\r\n":
            return None
        body += chunk[:size]
    return None


def discord_app(opener, token):
    """The ID of the app that `token` belongs to, or None unless a whole reply from Discord gives exactly one."""
    if not TOKEN.fullmatch(token):
        return None
    request = urllib.request.Request("https://discord.com/api/v10/applications/@me", headers={
        "Authorization": f"Bot {token}", "User-Agent": "DiscordBot (https://github.com/TogetherWeOwn/two-bot-next, 1)"})
    with suppress(Exception):
        try:
            with opener.open(request, timeout=10) as response:
                body = whole_body(response)
                if response.status == 200 and body is not None:
                    return app_id(decode_json(body.decode())["id"])
        except urllib.error.HTTPError as error:
            # An open one holds Discord's reply, and Python can print that when it cleans up.
            error.close()
    return None


def compare(one, other):
    if one is None or other is None:
        return "unknown"
    return "match" if one == other else "different"


def main():
    opener = no_redirect_opener(use_proxy=False)
    apps = {"production": app_id(PRODUCTION_APP)}
    for name in STAGING:
        # No run can pass without production's ID, so Discord is not asked until there is one.
        apps[name] = discord_app(opener, os.environ.get(f"MUSIC_STAGING_{name}_TOKEN", "")) if apps["production"] else None
    outcomes = {f"{one} and {other}": compare(apps[one], apps[other]) for one, other in combinations(apps, 2)}
    for pair, outcome in outcomes.items():
        print(f"{pair}: {outcome}")
    return 0 if set(outcomes.values()) == {"different"} else 1


if __name__ == "__main__":
    sys.exit(main())
