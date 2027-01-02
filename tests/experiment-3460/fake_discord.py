#!/usr/bin/env python3
"""A loopback Discord for the two images. Made-up accounts, no outside network.

`run.py` starts it in a container that has no network, and the images under test
share that namespace. It serves:

- wss://gateway.discord.gg and ws://127.0.0.1:9001, the main gateway;
- http://127.0.0.1:9002, the REST API for the bot;
- wss://voice-1.discord.media, a voice server that forms a real two-member DAVE
  (MLS) group from the workers' own key packages, then checks and relays audio;
- https://music.internal, the control plane an idle music session reports to.

It writes what it saw to /out/fake.json.
"""

import asyncio
import base64
from collections import Counter
import fcntl
import hashlib
import json
import os
from pathlib import Path
import socket
import ssl
import statistics
import struct
import time

from cryptography.exceptions import InvalidTag
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.hazmat.primitives.ciphers.aead import ChaCha20Poly1305

OUT = Path("/out/fake.json")
PUBLIC_MEDIA_IP = "25.77.34.1"
MODE = "aead_xchacha20_poly1305_rtpsize"
# UDP audio can overtake the Speaking and leave messages sent over TLS.
RELAY_DELAY = 0.25
GUILD, CHANNEL = 222200000000000001, 333300000000000001
USERS = {"player": 444400000000000001, "listener": 444400000000000002, "bot": 999}
SSRCS = {USERS["player"]: 1001, USERS["listener"]: 1002}
SEEN = {"identified": [], "gateway_closed": 0, "rest": Counter(), "dave_group": False,
        "rtp_frames": 0, "rtp_rejected": 0, "rtp_gaps": 0, "dave_marked": 0,
        "rtp_bytes": 0, "sizes": [], "relayed": 0}
ARRIVALS = []


def record():
    gaps = [b - a for a, b in zip(ARRIVALS, ARRIVALS[1:])]
    seen = SEEN | {"rest": dict(SEEN["rest"]),
                   "median_gap_ms": round(statistics.median(gaps) * 1000, 1) if gaps else None}
    partial = OUT.with_suffix(".tmp")
    partial.write_text(json.dumps(seen, indent=2) + "\n")
    partial.replace(OUT)


class WebSocket:
    def __init__(self, reader, writer):
        self.reader, self.writer = reader, writer

    async def accept(self):
        head = (await self.reader.readuntil(b"\r\n\r\n")).decode()
        key = next(line.split(":", 1)[1].strip() for line in head.split("\r\n")
                   if line.lower().startswith("sec-websocket-key:"))
        digest = hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()
        self.writer.write(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                          b"Sec-WebSocket-Accept: " + base64.b64encode(digest) + b"\r\n\r\n")

    async def send(self, payload, kind=None):
        kind = kind or (1 if isinstance(payload, str) else 2)
        data = payload.encode() if isinstance(payload, str) else payload
        size = len(data)
        head = bytes([0x80 | kind]) + (bytes([size]) if size < 126 else b"\x7e" + struct.pack(">H", size)
                                       if size < 65536 else b"\x7f" + struct.pack(">Q", size))
        self.writer.write(head + data)
        await self.writer.drain()

    async def op(self, op, data, **extra):
        await self.send(json.dumps({"op": op, "d": data, **extra}))

    async def messages(self):
        try:
            while True:
                first, second = await self.reader.readexactly(2)
                size = second & 0x7F
                if size > 125:
                    width = 2 if size == 126 else 8
                    size = int.from_bytes(await self.reader.readexactly(width), "big")
                mask = await self.reader.readexactly(4)
                data = await self.reader.readexactly(size)
                data = bytes(b ^ mask[i & 3] for i, b in enumerate(data))
                kind = first & 0x0F
                if kind == 8:
                    await self.send(data[:2], 8)
                    return
                if kind == 9:
                    await self.send(data, 10)
                elif kind in (1, 2):
                    yield kind == 1, data
        except (asyncio.IncompleteReadError, ConnectionError, ssl.SSLError):
            return


async def gateway(reader, writer, resume_url):
    socket_ = WebSocket(reader, writer)
    await socket_.accept()
    await socket_.op(10, {"heartbeat_interval": 45000})
    seq, user = 0, None

    async def dispatch(name, data):
        nonlocal seq
        seq += 1
        await socket_.op(0, data, s=seq, t=name)

    async for _, raw in socket_.messages():
        message = json.loads(raw)
        if message["op"] == 1:
            await socket_.op(11, None)
        elif message["op"] == 2:
            role = message["d"]["token"].removeprefix("Bot ").removeprefix("fake-")
            user = USERS[role]
            SEEN["identified"].append(role)
            record()
            await dispatch("READY", {
                "v": 10, "session_id": f"session-{role}", "resume_gateway_url": resume_url, "guilds": [],
                "user": {"id": str(user), "username": role, "discriminator": "0", "mfa_enabled": False,
                         "bot": True},
                "application": {"id": "1111", "flags": 0}})
        elif message["op"] == 4:
            state = message["d"]
            await dispatch("VOICE_STATE_UPDATE", {
                "guild_id": state["guild_id"], "channel_id": state["channel_id"], "user_id": str(user),
                "session_id": f"voice-{user}", "deaf": False, "mute": False,
                "self_deaf": state["self_deaf"], "self_mute": state["self_mute"], "self_video": False,
                "suppress": False, "request_to_speak_timestamp": None})
            if state["channel_id"]:
                await dispatch("VOICE_SERVER_UPDATE", {"guild_id": state["guild_id"], "token": f"token-{user}",
                                                       "endpoint": "voice-1.discord.media:443"})
    SEEN["gateway_closed"] += 1
    writer.close()
    record()


COMMANDS = {}


def commands(method, sent):
    if method == "PUT":
        COMMANDS.clear()
    for command in sent if method == "PUT" else [sent] if method == "POST" else []:
        COMMANDS[command["name"], command.get("type", 1)] = {
            "id": str(5000 + len(COMMANDS)), "application_id": "1111", "version": "1", "type": 1,
            "guild_id": str(GUILD), "default_member_permissions": None, "description": ""} | command
    return list(COMMANDS.values()) if method != "POST" else COMMANDS[sent["name"], sent.get("type", 1)]


async def rest(reader, writer):
    while True:
        try:
            head = (await reader.readuntil(b"\r\n\r\n")).decode()
        except (asyncio.IncompleteReadError, ConnectionError):
            writer.close()
            return
        method, path, _ = head.split("\r\n", 1)[0].split(" ")
        size = next((int(line.split(":")[1]) for line in head.lower().split("\r\n")
                     if line.startswith("content-length:")), 0)
        sent = await reader.readexactly(size)
        SEEN["rest"][f"{method} {path.split('?')[0]}"] += 1
        record()
        route = path.split("?")[0].removeprefix("/api/v10")
        user = {"id": str(USERS["bot"]), "username": "bot", "discriminator": "0", "bot": True}
        body = {"/users/@me": user,
                "/applications/@me": {"id": "1111", "name": "bot", "description": "", "flags": 0},
                f"/guilds/{GUILD}": {"id": str(GUILD), "name": "fake", "owner_id": "1", "roles": []},
                f"/guilds/{GUILD}/members/{USERS['bot']}": {"user": user, "roles": [], "deaf": False,
                                                          "mute": False, "flags": 0,
                                                          "joined_at": "2026-01-01T00:00:00+00:00"}}.get(route)
        if route == "/heartbeat":
            writer.write(b"HTTP/1.1 204 No Content\r\n\r\n")
            await writer.drain()
            continue
        if route.endswith("/commands"):
            body = commands(method, json.loads(sent or "null"))
        status = "200 OK" if method != "GET" or body is not None or route.endswith("s") else "404 Not Found"
        data = json.dumps(body if body is not None else [] if status[0] == "2"
                          else {"code": 10003, "message": "Unknown"}).encode()
        writer.write(f"HTTP/1.1 {status}\r\nContent-Type: application/json\r\n"
                     f"Content-Length: {len(data)}\r\n\r\n".encode() + data)
        await writer.drain()


# MLS framing: RFC 9420.

def vec(data):
    size = len(data)
    return (bytes([size]) if size < 64 else struct.pack(">H", 0x4000 | size) if size < 16384
            else struct.pack(">I", 0x80000000 | size)) + data


class Cursor:
    def __init__(self, data):
        self.data, self.at = data, 0

    def take(self, size):
        self.at += size
        if self.at > len(self.data):
            raise ValueError("truncated MLS message")
        return self.data[self.at - size:self.at]

    def uint(self, size):
        return int.from_bytes(self.take(size), "big")

    def vec(self):
        first = self.uint(1)
        extra = (1 << (first >> 6)) - 1
        size = first & 0x3F
        for byte in self.take(extra):
            size = size << 8 | byte
        return self.take(size)


def split_commit(data):
    """Split a client's `MLSMessage commit || Welcome` at the end of the commit."""
    at = Cursor(data)
    assert (at.uint(2), at.uint(2)) == (1, 1), "commit must be an MLS 1.0 public message"
    at.vec(), at.uint(8)
    assert at.uint(1) == 1, "commit sender must be a member"
    at.uint(4), at.vec()
    assert at.uint(1) == 3, "content must be a commit"
    at.vec()
    if at.uint(1):  # UpdatePath
        at.vec(), at.vec()
        assert at.uint(2) == 1, "credential must be basic"
        at.vec()
        for _ in range(5):
            at.vec()
        source = at.uint(1)
        if source == 1:
            at.take(16)
        elif source == 3:
            at.vec()
        at.vec(), at.vec(), at.vec()
    at.vec(), at.vec(), at.vec()  # signature, confirmation tag, membership tag
    return data[:at.at], data[at.at:]


SIGNER = ec.generate_private_key(ec.SECP256R1())
EXTERNAL_SENDER = vec(SIGNER.public_key().public_bytes(
    serialization.Encoding.X962, serialization.PublicFormat.UncompressedPoint)) + b"\0\1" + vec(b"fake")


def add_proposal(key_package):
    content = (vec(CHANNEL.to_bytes(8, "big")) + bytes(8)  # group, epoch 0
               + b"\2" + bytes(4) + vec(b"")               # external sender 0, no extra data
               + b"\2" + b"\0\1" + key_package)            # proposal: add
    signed = b"\0\1\0\1" + content
    signature = SIGNER.sign(vec(b"MLS 1.0 FramedContentTBS") + vec(signed), ec.ECDSA(hashes.SHA256()))
    return b"\0" + vec(signed + vec(signature))


MEMBERS = {}
SECRET = os.urandom(32)


def rotl(value, by):
    return (value << by | value >> 32 - by) & 0xFFFFFFFF


def hchacha20(key, nonce):
    state = [0x61707865, 0x3320646E, 0x79622D32, 0x6B206574, *struct.unpack("<8I", key), *struct.unpack("<4I", nonce)]
    for _ in range(10):
        for a, b, c, d in ((0, 4, 8, 12), (1, 5, 9, 13), (2, 6, 10, 14), (3, 7, 11, 15),
                           (0, 5, 10, 15), (1, 6, 11, 12), (2, 7, 8, 13), (3, 4, 9, 14)):
            for left, right, turn, by in ((a, b, d, 16), (c, d, b, 12), (a, b, d, 8), (c, d, b, 7)):
                state[left] = (state[left] + state[right]) & 0xFFFFFFFF
                state[turn] = rotl(state[turn] ^ state[left], by)
    return struct.pack("<8I", *state[:4], *state[12:])


class Media(asyncio.DatagramProtocol):
    def __init__(self):
        self.peers, self.last = {}, None

    def connection_made(self, transport):
        self.transport = transport

    def datagram_received(self, data, peer):
        if len(data) == 74 and data[:2] == b"\0\1":
            ssrc = data[4:8]
            self.peers[int.from_bytes(ssrc, "big")] = peer
            self.transport.sendto(b"\0\2" + data[2:4] + ssrc + peer[0].encode().ljust(64, b"\0")
                                  + struct.pack(">H", peer[1]), peer)
        elif len(data) > 32 and data[0] == 0x80:
            self.audio(data)

    def audio(self, data):
        nonce = data[-4:].ljust(24, b"\0")
        try:
            frame = ChaCha20Poly1305(hchacha20(SECRET, nonce[:16])).decrypt(
                bytes(4) + nonce[16:], data[12:-4], data[:12])
        except InvalidTag:
            SEEN["rtp_rejected"] += 1
            return
        ARRIVALS.append(time.monotonic())
        seq = int.from_bytes(data[2:4], "big")
        SEEN["rtp_gaps"] += self.last is not None and seq != (self.last + 1) & 0xFFFF
        self.last = seq
        SEEN["rtp_frames"] += 1
        SEEN["rtp_bytes"] += len(data)
        SEEN["sizes"].append(len(frame))
        SEEN["dave_marked"] += frame.endswith(b"\xfa\xfa")
        listener = self.peers.get(SSRCS[USERS["listener"]])
        if listener:
            asyncio.get_running_loop().call_later(RELAY_DELAY, self.relay, data, listener)
        record()

    def relay(self, data, listener):
        SEEN["relayed"] += 1
        self.transport.sendto(data, listener)
        record()


async def voice(reader, writer):
    link = WebSocket(reader, writer)
    await link.accept()
    await link.op(8, {"heartbeat_interval": 13750})
    user, seq = None, 0

    async def binary(target, op, payload):
        nonlocal seq
        seq += 1
        await target.send(struct.pack(">HB", seq, op) + payload)

    async for text, raw in link.messages():
        if text:
            message = json.loads(raw)
            op, data = message["op"], message["d"]
            if op == 0:
                assert data["max_dave_protocol_version"] == 1
                user = int(data["user_id"])
                MEMBERS[user] = {"link": link}
                await link.op(2, {"ssrc": SSRCS[user], "ip": PUBLIC_MEDIA_IP, "port": 5000, "modes": [MODE]})
            elif op == 1:
                assert data["data"]["mode"] == MODE
                await link.op(4, {"mode": MODE, "secret_key": list(SECRET), "dave_protocol_version": 1})
                others = [str(other) for other in MEMBERS if other != user]
                if others:
                    await link.op(11, {"user_ids": others})
                for other, member in MEMBERS.items():
                    if other != user:
                        await member["link"].op(11, {"user_ids": [str(user)]})
                await binary(link, 25, EXTERNAL_SENDER)
            elif op == 3:
                await link.op(6, {"t": data["t"]})
            elif op == 5:
                for other, member in MEMBERS.items():
                    if other != user:
                        await member["link"].op(5, data | {"user_id": str(user)})
        elif raw[0] == 26:
            MEMBERS[user]["package"] = raw[1:]
            if len(MEMBERS) == 2 and all("package" in member for member in MEMBERS.values()):
                founder = next(other for other in MEMBERS if other != user)
                await binary(MEMBERS[founder]["link"], 27, add_proposal(raw[1:]))
        elif raw[0] == 28:
            commit, welcome = split_commit(raw[1:])
            joiner = next(other for other in MEMBERS if other != user)
            await binary(link, 29, b"\0\0" + commit)
            await binary(MEMBERS[joiner]["link"], 30, b"\0\0" + welcome)
            SEEN["dave_group"] = True
    for member in [other for other, value in MEMBERS.items() if value["link"] is link]:
        del MEMBERS[member]
        await asyncio.sleep(2 * RELAY_DELAY)
        for value in MEMBERS.values():
            await value["link"].op(13, {"user_id": str(member)})
    writer.close()
    record()


def add_media_address():
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as control:
        address = struct.pack("16sH2s4s8x", b"lo:1", socket.AF_INET, b"", socket.inet_aton(PUBLIC_MEDIA_IP))
        fcntl.ioctl(control, 0x8916, address)  # SIOCSIFADDR


async def main():
    add_media_address()
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain("/tls/server.pem")
    names = {}

    async def secure(reader, writer):
        host = names.pop(writer.get_extra_info("ssl_object"), None)
        if host == "gateway.discord.gg":
            await gateway(reader, writer, "wss://gateway.discord.gg")
        elif host == "music.internal":
            await rest(reader, writer)
        else:
            await voice(reader, writer)

    tls.sni_callback = lambda link, name, _: names.__setitem__(link, name)
    await asyncio.start_server(secure, "127.0.0.1", 443, ssl=tls)
    await asyncio.start_server(lambda r, w: gateway(r, w, "ws://127.0.0.1:9001"), "127.0.0.1", 9001)
    await asyncio.start_server(rest, "127.0.0.1", 9002)
    await asyncio.get_running_loop().create_datagram_endpoint(Media, local_addr=(PUBLIC_MEDIA_IP, 5000))
    record()
    print("fake discord ready", flush=True)
    await asyncio.Event().wait()


if __name__ == "__main__":
    asyncio.run(main())
