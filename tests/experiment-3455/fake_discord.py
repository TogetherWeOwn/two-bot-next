"""A made-up Discord: one gateway socket and the REST routes the bot calls. Loopback only."""

import asyncio
import base64
import hashlib
import json
import re
import ssl
import struct
import time
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
# Public identifiers from the repository's own test fixtures (crates/bot/src/activation.rs). Not credentials.
GUILD = "326474832151838730"
APP = "1539711683898118154"
TOKEN = "MTUzOTcxMTY4Mzg5ODExODE1NA.mock.signature"
OWNER, TEXT, TEXT2, VOICE, VOICE2 = "998", "500", "501", "600", "601"
MEMBERS = [str(100000 + n) for n in range(107)]
INVITES = 10
COMMANDS = {"rank": "7001", "leaderboard": "7002", "help": "7003", "privacy": "7004"}


def now():
    return datetime.now(timezone.utc).isoformat(timespec="milliseconds")


def user(uid, bot=False):
    return {"id": uid, "username": f"made-up-{uid}", "discriminator": "0", "avatar": None, "bot": bot}


def member(uid, roles=(), joined="2026-01-01T00:00:00.000000+00:00"):
    return {"user": user(uid), "roles": list(roles), "deaf": False, "mute": False, "joined_at": joined,
            "flags": 0, "pending": False}


def guild():
    fixture = (ROOT / "crates/bot/tests/fixtures/voice_guild.json").read_text().replace('"100"', f'"{GUILD}"')
    data = json.loads(fixture)
    channel = {"guild_id": GUILD, "permission_overwrites": []}
    data["channels"] += [
        {**channel, "id": TEXT, "type": 0, "name": "text"}, {**channel, "id": TEXT2, "type": 0, "name": "text-2"},
        {**channel, "id": VOICE, "type": 2, "name": "voice", "bitrate": 64000, "user_limit": 0},
        {**channel, "id": VOICE2, "type": 2, "name": "voice-2", "bitrate": 64000, "user_limit": 0},
    ]
    data["roles"].append({**data["roles"][0], "id": "11", "name": "made-up", "position": 1})
    data["roles"][0]["permissions"] = str((1 << 10) | (1 << 11) | (1 << 20) | (1 << 21))
    data["members"] += [member(OWNER)] + [member(uid) for uid in MEMBERS]
    data["member_count"], data["presences"], data["threads"] = len(data["members"]), [], []
    data["joined_at"], data["unavailable"] = "2026-01-01T00:00:00.000000+00:00", False
    data["guild_scheduled_events"] = []
    return data


class Discord:
    def __init__(self):
        self.sequence, self.sent, self.calls, self.unknown = 0, {}, [], set()
        self.ready, self.socket = asyncio.Event(), None

    async def start(self, cert=None):
        ws = await asyncio.start_server(self._gateway, "127.0.0.1", 0)
        rest = await asyncio.start_server(self._rest, "127.0.0.1", 0)
        self.ws_url = "ws://127.0.0.1:%d" % ws.sockets[0].getsockname()[1]
        self.rest_url = "http://127.0.0.1:%d" % rest.sockets[0].getsockname()[1]
        self.servers = [ws, rest]
        if cert:
            tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            tls.load_cert_chain(*cert)
            tls.set_alpn_protocols(["http/1.1"])
            self.servers.append(await asyncio.start_server(self._rest, "127.0.0.1", 443, ssl=tls))

    async def send(self, kind, data):
        self.sequence += 1
        self.sent[self.sequence] = time.monotonic()
        await self._frame({"op": 0, "s": self.sequence, "t": kind, "d": data})
        return self.sequence

    async def _frame(self, packet):
        body = json.dumps(packet).encode()
        size = len(body)
        head = bytes([0x81, size]) if size < 126 else (
            b"\x81\x7e" + struct.pack("!H", size) if size < 65536 else b"\x81\x7f" + struct.pack("!Q", size))
        self.socket.write(head + body)
        await self.socket.drain()

    async def _gateway(self, reader, writer):
        request = (await reader.readuntil(b"\r\n\r\n")).decode()
        key = re.search(r"(?i)sec-websocket-key: *(\S+)", request).group(1)
        accept = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest())
        writer.write(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                     b"Sec-WebSocket-Accept: " + accept + b"\r\n\r\n")
        self.socket = writer
        await self._frame({"op": 10, "d": {"heartbeat_interval": 41250}})
        try:
            while True:
                first, second = await reader.readexactly(2)
                size = second & 127
                if size == 126:
                    size = struct.unpack("!H", await reader.readexactly(2))[0]
                elif size == 127:
                    size = struct.unpack("!Q", await reader.readexactly(8))[0]
                mask = await reader.readexactly(4)
                body = bytes(b ^ mask[i % 4] for i, b in enumerate(await reader.readexactly(size)))
                if first & 15 == 8:
                    break
                if first & 15 == 1:
                    await self._packet(json.loads(body))
        except (asyncio.IncompleteReadError, ConnectionError):
            pass
        writer.close()

    async def _packet(self, packet):
        if packet["op"] == 1:
            await self._frame({"op": 11, "d": None})
        elif packet["op"] == 2:
            await self.send("READY", {
                "v": 10, "user": {**user("999", True), "mfa_enabled": False}, "session_id": "made-up-session",
                "resume_gateway_url": self.ws_url, "guilds": [{"id": GUILD, "unavailable": True}],
                "application": {"id": APP, "flags": 0}})
            await self.send("GUILD_CREATE", guild())
            self.ready.set()

    async def _rest(self, reader, writer):
        try:
            while True:
                head = (await reader.readuntil(b"\r\n\r\n")).decode()
                method, path, _ = head.split("\r\n", 1)[0].split(" ")
                size = int((re.search(r"(?i)content-length: *(\d+)", head) or [0, 0])[1])
                body = await reader.readexactly(size) if size else b""
                status, reply = self._answer(method, path, body)
                data = b"" if reply is None else json.dumps(reply).encode()
                writer.write(b"HTTP/1.1 %d OK\r\nContent-Type: application/json\r\nContent-Length: %d\r\n\r\n"
                             % (status, len(data)) + data)
                await writer.drain()
        except (asyncio.IncompleteReadError, ConnectionError, ssl.SSLError):
            pass
        writer.close()

    def _answer(self, method, path, body):
        path = re.sub(r"^/api/v\d+", "", path)
        try:
            payload = json.loads(body) if body else None
        except ValueError:
            payload = "<binary>"
        self.calls.append((time.monotonic(), method, path, payload))
        bare = path.split("?")[0]
        message = {"id": "9000", "channel_id": TEXT, "author": user("999", True), "content": "", "timestamp": now(),
                   "edited_timestamp": None, "tts": False, "mention_everyone": False, "mentions": [],
                   "mention_roles": [], "attachments": [], "embeds": [], "pinned": False, "type": 0}
        if bare.endswith("/callback") or method == "DELETE":
            return 204, None
        if "/webhooks/" in bare or (method in ("POST", "PATCH") and bare.endswith("/messages")):
            return 200, message
        if bare == "/users/@me":
            return 200, {**user("999", True), "mfa_enabled": False}
        if bare in ("/oauth2/applications/@me", "/applications/@me"):
            return 200, {"id": APP, "name": "made-up", "description": "", "bot_public": False, "flags": 0,
                         "bot_require_code_grant": False, "verify_key": "0", "owner": user(OWNER)}
        if bare == "/gateway/bot":
            return 200, {"url": self.ws_url, "shards": 1, "session_start_limit":
                         {"total": 1000, "remaining": 1000, "reset_after": 0, "max_concurrency": 1}}
        if bare.endswith("/commands"):
            return 200, [{"id": cid, "application_id": APP, "guild_id": GUILD, "name": name, "description": name,
                          "type": 1, "version": "1", "default_member_permissions": None, "options": []}
                         for name, cid in COMMANDS.items()] if method == "GET" else payload
        if bare.endswith("/invites"):
            return 200, [{"code": f"made-up-{n}", "uses": n, "max_uses": 0, "max_age": 0, "temporary": False,
                          "created_at": "2026-01-01T00:00:00.000000+00:00", "type": 0,
                          "channel": {"id": TEXT, "name": "text", "type": 0}, "inviter": user(MEMBERS[0]),
                          "guild": {"id": GUILD, "name": "made-up", "features": [], "verification_level": 0,
                                    "nsfw_level": 0, "icon": None, "splash": None, "banner": None,
                                    "description": None, "vanity_url_code": None,
                                    "premium_subscription_count": 0}} for n in range(INVITES)]
        if match := re.fullmatch(r"/guilds/\d+/members/(\d+)", bare):
            return 200, member(match[1])
        if bare.endswith("/members"):
            return 200, [member(uid) for uid in [OWNER, *MEMBERS]] if "after=0" in path or "after" not in path else []
        if bare.endswith("/scheduled-events"):
            return 200, []
        if bare.endswith("/roles"):
            return 200, guild()["roles"]
        if bare.endswith("/channels") and method == "GET":
            return 200, guild()["channels"]
        if re.fullmatch(r"/guilds/\d+", bare):
            return 200, {**guild(), "approximate_member_count": len(MEMBERS), "approximate_presence_count": 7}
        self.unknown.add(f"{method} {re.sub(r'[0-9]{3,}', 'N', bare)}")
        return 404, {"message": "made-up 404", "code": 0}
