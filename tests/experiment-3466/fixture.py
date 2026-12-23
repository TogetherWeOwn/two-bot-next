import asyncio
import base64
import collections
import gzip
import hashlib
import json
import os
import re
import struct
import time
import zlib

GUILD = os.environ["FIXTURE_GUILD"]
APP = os.environ["FIXTURE_APP"]
BOT = APP
OWNER = "910000000000000003"
TEXT = "910000000000000010"
CATEGORY = "910000000000000011"
CREATOR = "910000000000000012"
MEMBERS = int(os.environ.get("FIXTURE_MEMBERS", "1000"))
HEARTBEAT_MS = int(os.environ.get("FIXTURE_HEARTBEAT_MS", "41250"))
PROBE_SECONDS = float(os.environ.get("FIXTURE_PROBE_SECONDS", "60"))
WORK = "/work"
PG_SOCKET = "/pg/.s.PGSQL.5432"

count = collections.Counter()
sql = collections.Counter()
sql_bytes = collections.Counter()
rest_log = collections.Counter()
state = {"seq": 0, "ws": None, "ready": None, "waiters": [], "probe": {}}
command_ids = {}


def member(i, extra=None):
    uid = str(920000000000000000 + i)
    body = {
        "user": {"id": uid, "username": f"member{i}", "discriminator": "0", "avatar": None, "global_name": f"Member {i}"},
        "roles": [str(930000000000000000 + rank) for rank in range(i % 6)],
        "joined_at": "2026-01-01T00:00:00.000000+00:00",
        "deaf": False, "mute": False, "flags": 0, "nick": None, "avatar": None,
    }
    body.update(extra or {})
    return body


def bot_member():
    return member(0, {"user": {"id": BOT, "username": "fixture-bot", "discriminator": "0", "avatar": None, "bot": True},
                      "roles": ["930000000000000007"]})


def roles():
    allow = str((1 << 3) | (1 << 10) | (1 << 20) | (1 << 4) | (1 << 24) | (1 << 28))
    out = [{"id": GUILD, "name": "@everyone", "position": 0, "permissions": "3146752"}]
    out += [{"id": str(930000000000000000 + i), "name": f"role {i}", "position": i + 1,
             "permissions": allow if i == 7 else "0"} for i in range(8)]
    return [{**r, "color": 0, "colors": {"primary_color": 0, "secondary_color": None, "tertiary_color": None},
             "hoist": False, "managed": False, "mentionable": False, "flags": 0} for r in out]


def channels():
    out = [{"id": CATEGORY, "type": 4, "name": "rooms", "parent_id": None},
           {"id": TEXT, "type": 0, "name": "general", "parent_id": None},
           {"id": CREATOR, "type": 2, "name": "create a room", "parent_id": CATEGORY, "bitrate": 64000, "user_limit": 0}]
    out += [{"id": str(940000000000000000 + i), "type": 0 if i % 3 else 2, "name": f"channel {i}", "parent_id": CATEGORY,
             **({} if i % 3 else {"bitrate": 64000, "user_limit": 0})} for i in range(40)]
    return [{**c, "guild_id": GUILD, "position": i, "permission_overwrites": []} for i, c in enumerate(out)]


def guild(full=False):
    body = {
        "id": GUILD, "name": "Fixture guild", "owner_id": OWNER, "afk_timeout": 300, "afk_channel_id": None,
        "application_id": None, "banner": None, "default_message_notifications": 1, "description": None,
        "discovery_splash": None, "emojis": [], "explicit_content_filter": 2, "features": [], "icon": None,
        "max_members": 500000, "max_presences": None, "mfa_level": 0, "nsfw_level": 0, "preferred_locale": "en-US",
        "premium_progress_bar_enabled": False, "premium_subscription_count": 0, "premium_tier": 0, "roles": roles(),
        "rules_channel_id": None, "splash": None, "stickers": [], "system_channel_flags": 0, "system_channel_id": None,
        "vanity_url_code": None, "verification_level": 1, "widget_channel_id": None, "widget_enabled": False,
        "public_updates_channel_id": None, "safety_alerts_channel_id": None,
        "approximate_member_count": MEMBERS, "approximate_presence_count": MEMBERS // 5,
    }
    if full:
        body |= {
            "channels": channels(), "threads": [], "stage_instances": [], "guild_scheduled_events": [],
            "soundboard_sounds": [], "joined_at": "2026-01-01T00:00:00.000000+00:00", "large": MEMBERS > 250,
            "member_count": MEMBERS, "members": [bot_member()] + [member(i) for i in range(1, min(MEMBERS, 250))],
            "presences": [{"user": {"id": str(920000000000000000 + i)}, "guild_id": GUILD, "status": "online",
                           "activities": [], "client_status": {"desktop": "online"}} for i in range(1, MEMBERS // 5)],
            "voice_states": [], "unavailable": False,
        }
    return body


class Socket:
    def __init__(self, reader, writer):
        self.reader, self.writer = reader, writer
        self.deflate = zlib.compressobj()

    def send(self, packet):
        raw = self.deflate.compress(json.dumps(packet, separators=(",", ":")).encode())
        raw += self.deflate.flush(zlib.Z_SYNC_FLUSH)
        head = bytes([0x82])
        head += bytes([len(raw)]) if len(raw) < 126 else (
            bytes([126]) + struct.pack(">H", len(raw)) if len(raw) < 65536 else bytes([127]) + struct.pack(">Q", len(raw)))
        self.writer.write(head + raw)
        count["gateway_down_bytes"] += len(head) + len(raw)
        count["gateway_down_frames"] += 1

    def dispatch(self, kind, data):
        state["seq"] += 1
        self.send({"op": 0, "s": state["seq"], "t": kind, "d": data})

    async def frame(self):
        head = await self.reader.readexactly(2)
        size, used = head[1] & 127, 2
        if size == 126:
            size, used = struct.unpack(">H", await self.reader.readexactly(2))[0], 4
        elif size == 127:
            size, used = struct.unpack(">Q", await self.reader.readexactly(8))[0], 10
        mask = await self.reader.readexactly(4)
        body = bytearray(await self.reader.readexactly(size))
        for i in range(size):
            body[i] ^= mask[i & 3]
        count["gateway_up_bytes"] += used + 4 + size
        count["gateway_up_frames"] += 1
        return head[0] & 15, bytes(body)


async def gateway(reader, writer):
    head = (await reader.readuntil(b"\r\n\r\n")).decode()
    key = re.search(r"(?i)sec-websocket-key: *(\S+)", head).group(1)
    accept = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()).decode()
    writer.write(("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                  f"Sec-WebSocket-Accept: {accept}\r\n\r\n").encode())
    count["gateway_connections"] += 1
    ws = Socket(reader, writer)
    state["ws"] = ws
    ws.send({"op": 10, "d": {"heartbeat_interval": HEARTBEAT_MS}})
    try:
        while True:
            op, body = await ws.frame()
            if op == 8:
                return
            if op == 9:
                writer.write(bytes([0x8A, len(body)]) + body)
                continue
            packet = json.loads(body)
            if packet["op"] == 1:
                count["heartbeats"] += 1
                ws.send({"t": None, "s": None, "op": 11, "d": None})
            elif packet["op"] == 2:
                state["seq"] = 0
                ws.dispatch("READY", {
                    "v": 10, "user": {"id": BOT, "username": "fixture-bot", "discriminator": "0", "mfa_enabled": False,
                                      "avatar": None, "bot": True},
                    "session_id": "fixture-session", "resume_gateway_url": "ws://127.0.0.1:9999",
                    "guilds": [{"id": GUILD, "unavailable": True}], "application": {"id": APP, "flags": 0}})
                ws.dispatch("GUILD_CREATE", guild(True))
                state["ready"] = time.monotonic()
            elif packet["op"] == 6:
                state["seq"] = max(state["seq"], packet["d"]["seq"])
                ws.dispatch("RESUMED", {})
                state["ready"] = time.monotonic()
            else:
                count[f"gateway_op_{packet['op']}"] += 1
    except (asyncio.IncompleteReadError, ConnectionError):
        pass
    finally:
        if state["ws"] is ws:
            state["ws"] = state["ready"] = None


def route(method, path, body):
    path, _, query = path.partition("?")
    path = path.removeprefix("/api/v10")
    if path == "/applications/@me" or path == "/oauth2/applications/@me":
        return 200, {"id": APP, "name": "fixture", "description": "", "flags": 0, "icon": None, "bot_public": False,
                     "bot_require_code_grant": False, "verify_key": "0" * 64, "team": None, "summary": ""}
    if path == "/users/@me":
        return 200, {"id": BOT, "username": "fixture-bot", "discriminator": "0", "avatar": None, "bot": True,
                     "mfa_enabled": False}
    if re.fullmatch(r"/applications/\d+(/guilds/\d+)?/commands", path):
        if method == "PUT":
            out = []
            for item in json.loads(body or b"[]"):
                cid = command_ids.setdefault(item["name"], str(950000000000000000 + len(command_ids)))
                out.append({"default_member_permissions": None, "type": 1, "description": "", **item, "id": cid,
                            "application_id": APP, "version": "1",
                            **({"guild_id": GUILD} if "/guilds/" in path else {})})
            state["commands"] = out
            return 200, out
        return 200, state.get("commands", [])
    if path == f"/guilds/{GUILD}":
        return 200, guild()
    if path == f"/guilds/{GUILD}/roles":
        return 200, roles()
    if path == f"/guilds/{GUILD}/channels":
        return 200, channels()
    if path == f"/guilds/{GUILD}/scheduled-events" or path == f"/guilds/{GUILD}/invites":
        return 200, []
    if path == f"/guilds/{GUILD}/members":
        after = int((re.search(r"after=(\d+)", query) or [0, "0"])[1])
        limit = int((re.search(r"limit=(\d+)", query) or [0, "1"])[1])
        rows = sorted([bot_member()] + [member(i) for i in range(1, MEMBERS)], key=lambda r: int(r["user"]["id"]))
        return 200, [r for r in rows if int(r["user"]["id"]) > after][:limit]
    found = re.fullmatch(rf"/guilds/{GUILD}/members/(\d+)", path)
    if found:
        return 200, bot_member() if found[1] == BOT else member(int(found[1]) - 920000000000000000)
    if path.startswith("/interactions/") or path.startswith("/webhooks/"):
        return (204, None) if method == "POST" else (200, {"id": "960000000000000001"})
    return 404, {"message": "Unknown fixture route", "code": 0}


async def rest(reader, writer):
    count["rest_connections"] += 1
    try:
        while True:
            head = await reader.readuntil(b"\r\n\r\n")
            at = time.monotonic_ns()
            method, path, _ = head.split(b"\r\n", 1)[0].decode().split(" ", 2)
            size = int((re.search(rb"(?i)content-length: *(\d+)", head) or [0, b"0"])[1])
            body = await reader.readexactly(size) if size else b""
            count["rest_up_bytes"] += len(head) + size
            status, answer = route(method, path, body)
            raw = b"" if answer is None else json.dumps(answer, separators=(",", ":")).encode()
            wire = (f"HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {len(raw)}\r\n\r\n").encode() + raw
            writer.write(wire)
            count["rest_down_bytes"] += len(wire)
            count["rest_calls"] += 1
            shape = re.sub(r"\d{6,}", ":id", path.partition("?")[0]).removeprefix("/api/v10")
            rest_log[f"{method} {shape} {status}"] += 1
            fired(f"{method} {path}", at)
    except (asyncio.IncompleteReadError, ConnectionError):
        pass
    finally:
        writer.close()


async def discord_tls(reader, writer):
    count["voice_rest_attempts"] += 1
    await reader.read(1)
    fired("TLS discord.com", time.monotonic_ns())
    writer.close()


def fired(what, at):
    for waiter in list(state["waiters"]):
        pattern, future = waiter
        if re.search(pattern, what) and not future.done():
            future.set_result(at)
            state["waiters"].remove(waiter)


async def postgres(reader, writer):
    count["pg_connections"] += 1
    count["pg_open"] += 1
    up_reader, up_writer = await asyncio.open_unix_connection(PG_SOCKET)
    names, portal, last = {}, {}, ["connect"]

    async def upward():
        started, pending = False, b""
        while data := await reader.read(65536):
            count["pg_up_bytes"] += len(data)
            begin = last[0]
            up_writer.write(data)
            pending += data
            while True:
                if not started:
                    if len(pending) < 4 or len(pending) < (size := struct.unpack(">I", pending[:4])[0]):
                        break
                    started = struct.unpack(">I", pending[4:8])[0] == 196608
                    pending = pending[size:]
                    continue
                if len(pending) < 5 or len(pending) < (size := 1 + struct.unpack(">I", pending[1:5])[0]):
                    break
                kind, body, pending = pending[:1], pending[5:size], pending[size:]
                count["pg_messages"] += 1
                if kind == b"P":
                    name, text = body.split(b"\0", 2)[:2]
                    names[name] = text.decode(errors="replace")
                    count["pg_parses"] += 1
                elif kind == b"B":
                    port, name = body.split(b"\0", 2)[:2]
                    portal[port] = names.get(name, "?")
                elif kind == b"E":
                    text = portal.get(body.split(b"\0", 1)[0], "?")
                    last[0] = re.sub(r"\s+", " ", text).strip()[:200]
                    sql[last[0]] += 1
                    count["pg_statements"] += 1
                elif kind == b"Q":
                    last[0] = re.sub(r"\s+", " ", body[:-1].decode(errors="replace")).strip()[:200]
                    sql[last[0]] += 1
                    count["pg_statements"] += 1
                if kind in (b"S", b"Q"):
                    count["pg_round_trips"] += 1
            sql_bytes[last[0] if data[:1] != b"S" else begin] += len(data)

    async def downward():
        while data := await up_reader.read(65536):
            count["pg_down_bytes"] += len(data)
            sql_bytes[last[0]] += len(data)
            writer.write(data)

    tasks = [asyncio.create_task(upward()), asyncio.create_task(downward())]
    await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
    for task in tasks:
        task.cancel()
    up_writer.close()
    writer.close()
    count["pg_open"] -= 1


async def fetch(path):
    reader, writer = await asyncio.open_connection("127.0.0.1", 8080)
    asks = "accept-encoding: gzip\r\n" if path == "/metrics" else ""
    request = f"GET {path} HTTP/1.1\r\nhost: c\r\n{asks}connection: close\r\n\r\n".encode()
    writer.write(request)
    raw = await reader.read()
    writer.close()
    head, _, body = raw.partition(b"\r\n\r\n")
    count["probe_up_bytes"] += len(request)
    count["probe_down_bytes"] += len(raw)
    if b"content-encoding: gzip" in head.lower():
        body = gzip.decompress(body)
    return int(head.split()[1]), body


async def worker():
    while True:
        await asyncio.sleep(PROBE_SECONDS)
        for path in ("/readyz", "/metrics"):
            try:
                status, body = await fetch(path)
                count[f"probe{path.replace('/', '_')}_{status}"] += 1
                state["probe"][path] = body.decode()
            except OSError:
                count["probe_failed"] += 1


def interaction(name):
    state["interactions"] = state.get("interactions", 0) + 1
    iid = str(((int(time.time() * 1000) - 1420070400000) << 22) + state["interactions"])
    return iid, {
        "id": iid, "application_id": APP, "type": 2, "token": f"token-{iid}", "version": 1,
        "attachment_size_limit": 10485760, "guild_id": GUILD, "channel_id": TEXT,
        "channel": {"id": TEXT, "type": 0, "name": "general"}, "authorizing_integration_owners": {"0": GUILD},
        "entitlements": [], "locale": "en-US", "app_permissions": "8", "context": 0,
        "member": member(5, {"permissions": "3146752"}),
        "data": {"id": command_ids.get(name, "1"), "name": name, "type": 1, "guild_id": GUILD, "options": []}}


async def expect(pattern, send, timeout=30):
    future = asyncio.get_running_loop().create_future()
    state["waiters"].append((pattern, future))
    begin = time.monotonic_ns()
    send()
    try:
        return (await asyncio.wait_for(future, timeout) - begin) / 1e6
    except asyncio.TimeoutError:
        return None


def loopback():
    for line in open("/proc/net/dev"):
        name, _, rest = line.partition(":")
        if name.strip() == "lo":
            fields = rest.split()
            return {"bytes": int(fields[8]), "packets": int(fields[9])}


async def control(reader, writer):
    request = json.loads(await reader.readline())
    verb = request["do"]
    if verb == "snapshot":
        answer = {"at": time.monotonic(), "count": dict(count), "sql": dict(sql), "sql_bytes": dict(sql_bytes), "rest": dict(rest_log),
                  "lo": loopback(), "ready": state["ready"] is not None}
    elif verb == "command":
        iid, body = interaction(request["name"])
        answer = {"ms": await expect(rf"POST .*/interactions/{iid}/", lambda: state["ws"].dispatch("INTERACTION_CREATE", body))}
    elif verb == "voice_join":
        body = {"guild_id": GUILD, "channel_id": CREATOR, "user_id": member(6)["user"]["id"], "member": member(6),
                "session_id": "voice", "deaf": False, "mute": False, "self_deaf": False, "self_mute": False,
                "self_video": False, "suppress": False, "request_to_speak_timestamp": None}
        answer = {"ms": await expect("TLS discord.com", lambda: state["ws"].dispatch("VOICE_STATE_UPDATE", body))}
    elif verb == "dispatch":
        state["ws"].dispatch(request["kind"], request["data"])
        answer = {}
    elif verb == "get":
        begin = time.monotonic_ns()
        status, body = await fetch(request["path"])
        answer = {"status": status, "body": body.decode(), "ms": (time.monotonic_ns() - begin) / 1e6}
    writer.write(json.dumps(answer).encode() + b"\n")
    await writer.drain()
    writer.close()


async def main():
    os.umask(0)
    servers = [await asyncio.start_server(gateway, "127.0.0.1", 9999), await asyncio.start_server(rest, "127.0.0.1", 8081),
               await asyncio.start_server(postgres, "127.0.0.1", 5432),
               await asyncio.start_server(discord_tls, "127.0.0.1", 443),
               await asyncio.start_unix_server(control, f"{WORK}/control")]
    print("fixture ready", flush=True)
    await asyncio.gather(worker(), *(server.serve_forever() for server in servers))


asyncio.run(main())
