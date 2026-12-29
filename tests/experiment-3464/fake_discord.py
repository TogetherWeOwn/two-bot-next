"""A Discord stand-in: REST (HTTP and TLS) plus a scripted gateway. Standard library only.

It keeps just enough state to tell a call that changes something from one that
does not: adding a role the member already holds, or answering an interaction
twice, is recorded with `changed: false`.
"""

from collections.abc import Callable
from copy import deepcopy
from pathlib import Path
from typing import cast, TypedDict

import base64
import hashlib
import json
import re
import socket
import ssl
import struct
import threading
import time
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import unquote, urlsplit

from replay_data import World, Payload, fields, expect_object, parse_json
from script_intake import require_int

WS_MAGIC = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"


class Call(TypedDict):
    method: str
    path: str
    body: object
    status: int
    changed: bool
    at: float


class Discord:
    def __init__(self, world: World):
        self.world = world
        self.lock = threading.RLock()
        self.calls: list[Call] = []
        self.log: list[tuple[float, str, str, int]] = []
        self.unknown: set[str] = set()
        self.members = {str(cast(Payload, m["user"])["id"]): deepcopy(m) for m in world["members"]}
        self.gone: set[str] = set()
        self.channels = {str(c["id"]): dict(c) for c in cast(list[Payload], world["guild"]["channels"])}
        self.messages: dict[str, dict[str, Payload]] = {}
        self.answered: set[str | tuple[str, str]] = set()
        self.commands: list[Payload] = []
        self.next_id = world["fresh_id"]
        for channel, message in world["messages"]:
            self.message(channel, message)["id"] = message["id"]
            self.messages[channel] = {str(m["id"]): m for m in self.messages[channel].values()}

    def fresh_id(self):
        self.next_id += 1
        return str(self.next_id)

    def member(self, user: str):
        return self.members.setdefault(user, {
            "user": {"id": user, "username": f"u{user}", "discriminator": "0", "avatar": None, "global_name": None},
            "roles": [], "joined_at": "2026-01-01T00:00:00.000000+00:00", "deaf": False, "mute": False,
            "flags": 0, "pending": False, "nick": None, "avatar": None})

    def happened(self, kind: str, data: Payload):
        """Keeps the member list in step with the joins and leaves that the gateway sends."""
        with self.lock:
            if kind == "GUILD_MEMBER_ADD":
                self.members[str(cast(Payload, data["user"])["id"])] = {k: v for k, v in data.items() if k != "guild_id"}
                self.gone.discard(str(cast(Payload, data["user"])["id"]))
            elif kind == "GUILD_MEMBER_REMOVE":
                self.members.pop(str(cast(Payload, data["user"])["id"]), None)
                self.gone.add(str(cast(Payload, data["user"])["id"]))

    def handle(self, method: str, path: str, body: Payload | list[Payload] | None):
        """Returns (status, payload). Mutations are appended to `calls`."""
        path = re.sub(r"^/api(/v\d+)?", "", path)
        with self.lock:
            status, payload, changed = self.route(method, path, body)
            self.log.append((round(time.time(), 3), method, path, status))
            if method != "GET":
                self.calls.append({"method": method, "path": path, "body": body, "status": status,
                                   "changed": changed and status < 300, "at": time.time()})
            return status, payload

    def message(self, channel: str, body: Payload | None) -> Payload:
        message: Payload = {
            "id": self.fresh_id(), "channel_id": channel, "content": (body or {}).get("content") or "",
            "author": self.world["bot_user"], "timestamp": now_iso(), "edited_timestamp": None, "tts": False,
            "mention_everyone": False, "mentions": [], "mention_roles": [], "attachments": [],
            "embeds": (body or {}).get("embeds") or [], "components": (body or {}).get("components") or [],
            "pinned": False, "type": 0, "flags": 0, "nonce": (body or {}).get("nonce")}
        self.messages.setdefault(channel, {})[str(message["id"])] = message
        return message

    def route(self, method: str, path: str, request: Payload | list[Payload] | None) -> tuple[int, object, bool]:
        body = request if isinstance(request, dict) else {}
        world, guild = self.world, self.world["guild"]
        g = f"/guilds/{guild['id']}"

        def hit(pattern: str):
            return re.fullmatch(pattern, path)

        if method == "GET":
            if path in ("/users/@me",):
                return 200, world["bot_user"], False
            if path in ("/applications/@me", "/oauth2/applications/@me"):
                return 200, world["application"], False
            if path in ("/gateway", "/gateway/bot"):
                return 200, {"url": world.get("gateway_url", "ws://127.0.0.1:8081"), "shards": 1, "session_start_limit": {
                    "total": 1000, "remaining": 999, "reset_after": 1000, "max_concurrency": 1}}, False
            if path == g:
                hidden = ("members", "presences", "voice_states")
                return 200, {**{k: v for k, v in guild.items() if k not in hidden},
                             "approximate_member_count": 9, "approximate_presence_count": 3}, False
            if path == g + "/channels":
                return 200, list(self.channels.values()), False
            if path == g + "/roles":
                return 200, guild["roles"], False
            if path == g + "/members":
                return 200, list(self.members.values()), False
            if m := hit(re.escape(g) + r"/members/(\d+)"):
                if m[1] in self.gone or m[1] not in self.members:
                    return 404, {"code": 10007, "message": "Unknown Member"}, False
                return 200, self.member(m[1]), False
            if hit(r"/users/\d+"):
                return 200, self.member(path.split("/")[2])["user"], False
            if path == g + "/audit-logs":
                return 200, {"audit_log_entries": [], "users": [], "webhooks": [], "integrations": [],
                             "guild_scheduled_events": [], "threads": [], "application_commands": [],
                             "auto_moderation_rules": []}, False
            if m := hit(r"/channels/(\d+)"):
                existing = self.channels.get(m[1])
                return (200, existing, False) if existing else (404, {"code": 10003, "message": "Unknown Channel"}, False)
            if m := hit(r"/channels/(\d+)/messages"):
                return 200, sorted(self.messages.get(m[1], {}).values(), key=lambda x: -int(str(x["id"]))), False
            if m := hit(r"/channels/(\d+)/messages/(\d+)"):
                found = self.messages.get(m[1], {}).get(m[2])
                return (200, found, False) if found else (404, {"code": 10008, "message": "Unknown Message"}, False)
            if "/commands" in path:
                return 200, self.commands if path.endswith("/commands") else [], False
            if path.endswith(("/invites", "/scheduled-events", "/webhooks", "/bans", "/emojis", "/stickers")):
                return 200, [], False
            self.unknown.add(f"{method} {re.sub(r'[0-9]{5,}', '<id>', path)}")
            return 404, {"code": 0, "message": "not modelled"}, False

        if m := hit(r"/interactions/(\d+)/([^/]+)/callback"):
            if m[1] in self.answered:
                return 400, {"code": 40060, "message": "Interaction has already been acknowledged."}, False
            self.answered.add(m[1])
            return 204, None, True
        if hit(r"/webhooks/\d+/[^/]+(/messages/[^/]+)?"):
            return 200, self.message("0", body), True
        if m := hit(re.escape(g) + r"/members/(\d+)/roles/(\d+)"):
            roles = cast(list[str], self.member(m[1])["roles"])
            changed = (m[2] in roles) != (method == "PUT")
            if changed:
                roles.append(m[2]) if method == "PUT" else roles.remove(m[2])
            return 204, None, changed
        if m := hit(re.escape(g) + r"/members/(\d+)"):
            return 200, self.member(m[1]), True
        if path == g + "/channels" and method == "POST":
            channel: Payload = {"id": self.fresh_id(), "guild_id": guild["id"], "permission_overwrites": [], "position": 99, **body}
            self.channels[str(channel["id"])] = channel
            return 201, channel, True
        if m := hit(r"/channels/(\d+)/messages"):
            return 200, self.message(m[1], body), True
        if m := hit(r"/channels/(\d+)/messages/(\d+)"):
            known = self.messages.setdefault(m[1], {})
            if method == "DELETE":
                gone = (m[1], m[2]) in self.answered
                self.answered.add((m[1], m[2]))
                known.pop(m[2], None)
                return (404, {"code": 10008, "message": "Unknown Message"}, False) if gone else (204, None, True)
            return 200, known.get(m[2]) or self.message(m[1], body), True
        if "/reactions/" in path:
            return 204, None, True
        if "/commands" in path:
            if isinstance(request, list):
                self.commands = [{"id": command_id(str(c["name"])), "application_id": world["application"]["id"],
                                  "guild_id": guild["id"], "version": "1", "type": 1, **c} for c in request]
                return 200, self.commands, True
            command: Payload = {"id": self.fresh_id(), "application_id": world["application"]["id"], "guild_id": guild["id"],
                       "version": "1", "type": 1, **(body or {})}
            if method == "POST":
                self.commands.append(command)
            return (204, None, True) if method == "DELETE" else (200, command, True)
        if m := hit(r"/channels/(\d+)"):
            channel = self.channels.get(m[1]) or {"id": m[1], "type": 0}
            if method == "DELETE":
                return (200, channel, True) if self.channels.pop(m[1], None) else (404, {"code": 10003}, False)
            channel.update(body or {})
            return 200, channel, True
        if path == "/users/@me/channels":
            return 200, {"id": str(int(str(body["recipient_id"])) + 1), "type": 1, "recipients": []}, False
        if hit(r"/channels/\d+/(typing|permissions/\d+)"):
            return 204, None, True
        self.unknown.add(f"{method} {re.sub(r'[0-9]{5,}', '<id>', path)}")
        return 404, {"code": 0, "message": "not modelled"}, False


def command_id(name: str):
    """Stable, so a made-up interaction can name a command the bot published."""
    return str(1_620_000_000_000_000_000 + zlib.crc32(name.encode()))


def now_iso():
    return time.strftime("%Y-%m-%dT%H:%M:%S.000000+00:00", time.gmtime())


def serve_rest(discord: Discord, port: int, tls: tuple[Path, Path] | None = None):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def answer(self):
            raw = self.rfile.read(int(self.headers.get("Content-Length") or 0))
            kind = self.headers.get("Content-Type") or ""
            if "multipart" in kind:
                part = raw.partition(b'name="payload_json"')[2]
                raw = part.partition(b"\r\n\r\n")[2].partition(b"\r\n--")[0]
            try:
                value = parse_json(raw) if raw else None
                if isinstance(value, list):
                    body = [fields(expect_object(item)) for item in value]
                else:
                    body = fields(expect_object(value)) if value is not None else None
            except ValueError:
                body = None
            status, payload = discord.handle(self.command, unquote(urlsplit(self.path).path), body)
            data = b"" if payload is None else json.dumps(payload).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        do_GET = do_POST = do_PUT = do_PATCH = do_DELETE = answer

        def log_message(self, *args: object):
            pass

    server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    server.daemon_threads = True
    if tls:
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.minimum_version = ssl.TLSVersion.TLSv1_2
        context.load_cert_chain(*tls)
        server.socket = context.wrap_socket(server.socket, server_side=True)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


class Connection:
    """One bot's gateway session. `seq` is the last sequence handed out."""

    def __init__(self, sock: socket.socket, name: str):
        self.sock, self.session, self.seq = sock, name, 0
        self.lock = threading.Lock()
        self.identified = threading.Event()
        self.open = True

    def raw(self, payload: object, opcode=1):
        data = payload if isinstance(payload, bytes) else json.dumps(payload).encode()
        head = bytes([0x80 | opcode])
        if len(data) < 126:
            head += bytes([len(data)])
        elif len(data) < 65536:
            head += b"\x7e" + struct.pack(">H", len(data))
        else:
            head += b"\x7f" + struct.pack(">Q", len(data))
        with self.lock:
            try:
                self.sock.sendall(head + data)
            except OSError:
                self.open = False

    def dispatch(self, kind: str, data: Payload, seq: int | None = None):
        if seq is None:
            self.seq += 1
            seq = self.seq
        self.raw({"op": 0, "s": seq, "t": kind, "d": data})
        return seq

    def read_exact(self, count: int):
        data = b""
        while len(data) < count:
            chunk = self.sock.recv(count - len(data))
            if not chunk:
                raise ConnectionError
            data += chunk
        return data

    def frames(self):
        while True:
            first, second = self.read_exact(2)
            size = second & 0x7F
            if size == 126:
                size = int.from_bytes(self.read_exact(2), "big")
            elif size == 127:
                size = int.from_bytes(self.read_exact(8), "big")
            mask = self.read_exact(4) if second & 0x80 else b"\0\0\0\0"
            data = bytes(b ^ mask[i % 4] for i, b in enumerate(self.read_exact(size)))
            yield first & 0x0F, data


class Gateway:
    """Accepts any number of bots. Every RESUME is refused, so a restart gets a new session."""

    def __init__(self, port: int, ready: Callable[[Connection], None]):
        self.connections: list[Connection] = []
        self.ready, self.arrived = ready, threading.Condition()
        self.listener = socket.create_server(("127.0.0.1", port))
        threading.Thread(target=self.accept, daemon=True).start()

    def accept(self):
        while True:
            sock = self.listener.accept()[0]
            threading.Thread(target=self.serve, args=(sock,), daemon=True).start()

    def serve(self, sock: socket.socket):
        request = b""
        while b"\r\n\r\n" not in request:
            request += sock.recv(4096)
        match = re.search(rb"(?i)sec-websocket-key: *(\S+)", request)
        if not match:
            sock.close()
            return
        key = match[1].decode()
        accept = base64.b64encode(hashlib.sha1((key + WS_MAGIC).encode()).digest()).decode()
        sock.sendall(("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                      f"Sec-WebSocket-Accept: {accept}\r\n\r\n").encode())
        connection = Connection(sock, f"session-{len(self.connections)}-{time.monotonic_ns()}")
        connection.raw({"op": 10, "s": None, "t": None, "d": {"heartbeat_interval": 41250}})
        try:
            for opcode, data in connection.frames():
                if opcode == 8:
                    connection.raw(data[:2], 8)
                    break
                if opcode == 9:
                    connection.raw(data, 10)
                if opcode != 1:
                    continue
                op = require_int(expect_object(parse_json(data)), "op")
                if op == 1:
                    connection.raw({"op": 11, "s": None, "t": None, "d": None})
                elif op == 6:
                    connection.raw({"op": 9, "s": None, "t": None, "d": False})
                elif op == 2:
                    self.ready(connection)
                    with self.arrived:
                        self.connections.append(connection)
                        self.arrived.notify_all()
        except (ConnectionError, OSError):
            pass
        connection.open = False
        sock.close()

    def wait(self, count: int, timeout=60):
        with self.arrived:
            if not self.arrived.wait_for(lambda: len(self.connections) >= count, timeout):
                raise RuntimeError(f"only {len(self.connections)} of {count} gateway connections arrived")
            return self.connections[count - 1]
