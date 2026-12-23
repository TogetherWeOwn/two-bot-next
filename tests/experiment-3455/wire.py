"""Count PostgreSQL exchanges between a client and a server.

One exchange is one request the client sends and then waits on: everything up to a Sync or a
simple Query, answered by one ReadyForQuery. That includes what a statement log never shows,
such as SQLx's pool pings (a bare Sync) and first-use prepares.
"""

import asyncio
import re
import struct
import time


class Exchange:
    __slots__ = ("at", "conn", "sql", "kind", "failed", "alone")

    def __init__(self, conn, sql, kind, alone):
        self.at, self.conn, self.sql, self.kind, self.alone = time.monotonic(), conn, sql, kind, alone
        self.failed = False


class Wire:
    """A loopback proxy that keeps every finished exchange in `done`, in order."""

    def __init__(self, upstream_port):
        self.upstream_port = upstream_port
        self.done, self.open, self.conns = [], 0, 0

    async def start(self):
        self.server = await asyncio.start_server(self._serve, "127.0.0.1", 0)
        return self.server.sockets[0].getsockname()[1]

    async def _serve(self, reader, writer):
        up_reader, up_writer = await asyncio.open_connection("127.0.0.1", self.upstream_port)
        self.conns += 1
        link = _Link(self, self.conns)
        await asyncio.gather(
            self._pump(reader, up_writer, link.client),
            self._pump(up_reader, writer, link.server),
            return_exceptions=True,
        )
        self.open -= len(link.waiting)

    async def _pump(self, reader, writer, observe):
        try:
            while data := await reader.read(65536):
                observe(data)
                writer.write(data)
                await writer.drain()
        except ConnectionError:
            pass
        writer.close()


class _Link:
    def __init__(self, wire, conn):
        self.wire, self.conn = wire, conn
        self.up, self.down = b"", b""
        self.started = False
        self.waiting = []
        self.sql, self.kinds, self.statements = [], set(), {}

    def client(self, data):
        self.up += data
        while True:
            head = 1 if self.started else 0
            if len(self.up) < head + 4:
                return
            size = head + struct.unpack_from("!I", self.up, head)[0]
            if len(self.up) < size:
                return
            message, self.up = self.up[:size], self.up[size:]
            if not self.started:
                # SSLRequest and GSSENCRequest are answered with one byte, then startup follows.
                if struct.unpack_from("!I", message, 4)[0] in (80877103, 80877104):
                    continue
                self.started = True
                self._sent("connect", "connect")
                continue
            self._message(chr(message[0]), message[5:])

    def _message(self, kind, body):
        if kind == "P":
            name, sql = body.split(b"\0", 2)[:2]
            self.statements[name] = sql.decode()
            self.sql.append(sql.decode())
            self.kinds.add("prepare")
        elif kind == "B":
            name = body.split(b"\0", 2)[1]
            self.sql.append(self.statements.get(name, "?"))
            self.kinds.add("execute")
        elif kind == "C":
            self.kinds.add("close")
        elif kind == "Q":
            self._sent(body.rstrip(b"\0").decode(), "simple")
        elif kind == "S":
            which = next((k for k in ("execute", "prepare", "close") if k in self.kinds), "ping")
            self._sent(self.sql[-1] if self.sql else which, which)
            self.sql, self.kinds = [], set()

    def _sent(self, sql, kind):
        self.waiting.append(Exchange(self.conn, re.sub(r"\s+", " ", sql).strip(), kind, not self.waiting))
        self.wire.open += 1

    def server(self, data):
        self.down += data
        if self.down[:1] in (b"N", b"S") and not self.started:
            self.down = self.down[1:]
        while len(self.down) >= 5:
            size = 1 + struct.unpack_from("!I", self.down, 1)[0]
            if len(self.down) < size:
                return
            kind, self.down = chr(self.down[0]), self.down[size:]
            if kind == "E" and self.waiting:
                self.waiting[0].failed = True
            elif kind == "Z" and self.waiting:
                finished = self.waiting.pop(0)
                finished.at = time.monotonic()
                self.wire.open -= 1
                self.wire.done.append(finished)
