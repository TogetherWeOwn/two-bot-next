#!/usr/bin/env python3
"""Compare the Discord apps of the three Music staging tokens with production's app and with each other.

Discord says which app a token belongs to. That takes one GET per token, which opens no session and changes nothing.
Run logs are public, so the output is six fixed lines that end in `match`, `different` or `unknown`. No ID, token,
status or reply is ever printed. Exit 0 needs six times `different`. It does not show that any player exited.
"""
from contextlib import closing, suppress
import http.client
from itertools import combinations
import os
from pathlib import Path
import re
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from script_intake import decode_json

# The ID of the Discord app that Music production plays as, which is not Owen's. Empty turns the check off.
# Set it only in a reviewed pull request, to the ID that Discord returned for the token production uses. The holder of
# that token reads it and a second person confirms it, because a wrong ID here would show up as `different`.
PRODUCTION_APP = ""
STAGING = ("S1", "S2", "S3")
ID = re.compile(r"[1-9][0-9]{16,19}")
TOKEN = re.compile(r"[A-Za-z0-9_-]+(?:\.[A-Za-z0-9_-]+){2}")
READ_LIMIT = 65536
HEADER_LIMIT = 100
STATUS = re.compile(rb"HTTP/(1\.[01]) 200(?: [\t -~]*)?\r\n")
HEADER = re.compile(rb"(?:([!#$%&'*+.^_`|~0-9A-Za-z-]+):([\t -~\x80-\xff]*))?\r\n")
# A chunk extension is refused, broken or not, because nothing here needs one.
CHUNK = re.compile(rb"([0-9A-Fa-f]+)\r\n")
FRAMING = (b"content-length", b"transfer-encoding")


def app_id(value):
    """`value` if it can be the ID of a Discord app, which is an unsigned 64-bit number, else None."""
    return value if isinstance(value, str) and ID.fullmatch(value) and int(value) < 2 ** 64 else None


def next_line(stream, pattern):
    """The match of `pattern` with the next line. Raises unless it matches all of the line, CR LF included."""
    found = pattern.fullmatch(stream.readline(READ_LIMIT))
    if not found:
        raise ValueError("malformed line")
    return found


def next_bytes(stream, size, end=b""):
    """The next `size` bytes. Raises unless all of them arrive and `end` follows."""
    if size > READ_LIMIT:
        raise ValueError("too long")
    data = stream.read(size + len(end))
    if len(data) != size + len(end) or not data.endswith(end):
        raise ValueError("cut or malformed")
    return data[:size]


def framing(stream):
    """The headers down to the next empty line that say where a body ends."""
    found = []
    for _ in range(HEADER_LIMIT):
        name, value = next_line(stream, HEADER).groups()
        if name is None:
            return found
        if name.lower() in FRAMING:
            found.append((name.lower(), value.strip().lower()))
    raise ValueError("too many headers")


def whole_body(stream):
    """The body of the reply in `stream`. Raises unless exactly one header says where it ends and it ends there.

    This reads the reply itself because http.client accepts broken ones without an error. It returns a short body, ignores
    a length beside chunks, does not check where a chunk ends and lets a lone CR hide a header or make one up.
    """
    version = next_line(stream, STATUS)[1]
    (name, value), = framing(stream)
    if name == b"content-length" and value.isdigit():
        return next_bytes(stream, int(value))
    if (version, name, value) != (b"1.1", b"transfer-encoding", b"chunked"):
        raise ValueError("unclear end")
    body = b""
    while size := int(next_line(stream, CHUNK)[1], 16):
        body += next_bytes(stream, size, b"\r\n")
        if len(body) > READ_LIMIT:
            raise ValueError("too long")
    if framing(stream):
        raise ValueError("a second end below the chunks")
    return body


def discord_app(token):
    """The ID of the app that `token` belongs to, or None unless a whole reply from Discord gives exactly one."""
    if not TOKEN.fullmatch(token):
        return None
    headers = {"Authorization": f"Bot {token}", "User-Agent": "DiscordBot (https://github.com/TogetherWeOwn/two-bot-next, 1)", "Connection": "close"}
    # This connection follows no redirect and uses no proxy.
    with suppress(Exception), closing(http.client.HTTPSConnection("discord.com", timeout=10)) as connection:
        connection.request("GET", "/api/v10/applications/@me", headers=headers)
        with connection.sock.makefile("rb") as reply:
            return app_id(decode_json(whole_body(reply).decode())["id"])
    return None


def compare(one, other):
    if one is None or other is None:
        return "unknown"
    return "match" if one == other else "different"


def main():
    apps = {"production": app_id(PRODUCTION_APP)}
    for name in STAGING:
        # No run can pass without production's ID, so Discord is not asked until there is one.
        apps[name] = discord_app(os.environ.get(f"MUSIC_STAGING_{name}_TOKEN", "")) if apps["production"] else None
    outcomes = {f"{one} and {other}": compare(apps[one], apps[other]) for one, other in combinations(apps, 2)}
    for pair, outcome in outcomes.items():
        print(f"{pair}: {outcome}")
    return 0 if set(outcomes.values()) == {"different"} else 1


if __name__ == "__main__":
    sys.exit(main())
