"""Replays made-up Discord events against the real bot binary and counts duplicated and lost effects.

  python3 replay.py --bot target/debug/two-bot --label head --work /tmp/x3464 --out head.json

Each delivery runs in its own network namespace with only a loopback device, a
fake Discord and a fresh copy of a throwaway Postgres database, so nothing here
can reach a live service. An effect is one database row or one Discord call
that changed something. See README.md for the deliveries and how rows compare.
"""

import argparse
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import events
import whole_content
from replay_data import Event, Effects, Payload, read_spec, fields, expect_object, parse_json
from fake_discord import Connection, Discord, Gateway, serve_rest

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
PG = Path(os.environ.get("PG_BIN", "/usr/lib/postgresql/18/bin"))
TOKEN = "MTQ2OTEzNzYzNjY2Mzc1ODg4OA.mock.signature"  # the public fixture token; its first part is the fake app id

# delivery -> (the delivery it must match, what it does)
DELIVERIES: dict[str, tuple[str | None, str]] = {
    "once": (None, "every event once"),
    "once again": ("once", "the same run a second time, to show the noise"),
    "resume": ("once", "same session, same sequence"),
    "back to back": ("once", "same session, next sequence, no gap"),
    "later": ("once", "same session, new sequence, after every other event"),
    "restart": ("once", "new process and new session"),
    "two bots": ("once", "two live processes, one database, same moment"),
    "real repeat": (None, "the same thing really happens again"),
    "real repeat, back to back": ("real repeat", "every one of those events twice"),
    "real repeat, two bots": ("real repeat", "every one of those events to both processes"),
}

# Tables no event writes: the session cursor, the send lane, seeded settings and what the timed jobs keep.
# The last line holds work queues. What their work did is counted where it lands: a Discord call or an audit row.
IGNORED_TABLES = {"gateway_sessions", "gateway_boot_directives", "discord_send_admission", "automation_commands",
                  "game_activity_guild_aggregates", "guild_settings_revision", "level_role_rewards", "presence_probe",
                  "rank_ladder", "rollback_journal", "rollback_watermarks", "voice_creators", "web_contract_meta",
                  "gateway_onboarding_jobs", "self_role_exchanges", "self_role_exchange_baselines"}
# Rows that carry no made-up id. Only one case can have caused each of these.
UNNAMED = {"MESSAGE_DELETE_BULK": "messages bulk deleted", "MESSAGE_REACTION_REMOVE_ALL": "all reactions cleared",
           "MESSAGE_REACTION_REMOVE_EMOJI": "one emoji cleared", "GUILD_CREATE": "server unavailable and back",
           "GUILD_INTEGRATIONS_UPDATE": "integrations changed", "GUILD_UPDATE": "server updated",
           "sticky": "message in a sticky channel"}
VOLATILE = re.compile(r"(^id$|^event_order$|_at$|_at_ms$|_ms$|_time$|^seq$|session_id$|dedup_key|idempotency_key|claim_token|nonce|"
                      r"last_seen|^day$|^window|expires|digest|_hash$|lease|attempts|latency|duration|seconds$|ended|started|"
                      r"^occurred|^received|cursor|generation|revision)")


def run(*argv: str | Path, input: str | None = None, cwd: Path | None = None):
    done = subprocess.run([str(a) for a in argv], capture_output=True, text=True, input=input, cwd=cwd)
    if done.returncode:
        raise RuntimeError(f"{argv[0]} failed ({done.returncode}): {done.stderr[-2000:]}")
    return done.stdout


class Database:
    def __init__(self, sockets: Path | str):
        self.sockets = str(sockets)

    def psql(self, sql: str, db="postgres"):
        return run(PG / "psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-h", self.sockets, "-U", "bot", "-d", db, input=sql)

    def start(self, data: Path):
        run(PG / "initdb", "-D", data, "-U", "bot", "-A", "trust", "--no-sync", "-E", "UTF8", "--locale=C")
        run(PG / "pg_ctl", "-D", data, "-w", "-l", data / "log", "-o",
            f"-k {self.sockets} -c listen_addresses= -c fsync=off -c synchronous_commit=off -c full_page_writes=off "
            "-c max_connections=400 -c shared_buffers=256MB", "start")

    def template(self, source: Path):
        self.psql("CREATE DATABASE base")
        for crate in ("store", "cutover"):
            for path in sorted((source / f"crates/{crate}/migrations").glob("*.sql")):
                self.psql(f"BEGIN;\n{path.read_text()}\nCOMMIT;", "base")
        self.psql((source / "sql/web_v1.sql").read_text(), "base")
        s, g = events.SHARED, events.GUILD
        self.psql(f"""
          INSERT INTO automation_commands (guild_id, name, description, template, text_trigger, created_by, created_at, updated_by, updated_at)
            VALUES ('{g}', 'hello', 'says hello', 'Hello there', '!hello', '{s["owner"]}', now(), '{s["owner"]}', now());
          INSERT INTO sticky_messages (guild_id, channel_id, body, debounce_seconds, created_by, created_at, updated_by, updated_at)
            VALUES ('{g}', '{s["sticky"]}', 'Read the pins', 1, '{s["owner"]}', now(), '{s["owner"]}', now());
          INSERT INTO voice_creators (guild_id, channel_id, name_template) VALUES ('{g}', '{s["generator"]}', 'Room');
          INSERT INTO level_role_rewards (guild_id, level, role_id) VALUES ('{g}', 1, '{s["level_role"]}');
        """, "base")


def bot_env(port: int, database: str, work: Path) -> dict[str, str]:
    s = events.SHARED
    def option(role: str):
        return [{"key": "one", "label": "One", "roleId": s[role], "permissions": "0", "emoji": "✅"}]
    panels: list[Payload] = [
        {"id": "menu", "channelId": s["panel"], "messageId": s["panel_message"], "mode": "reaction",
         "options": option("reaction_role")},
        {"id": "buttons", "channelId": s["general"], "messageId": s["button_message"], "mode": "button",
         "options": option("button_role")}]
    on = {f"TWO_{name}": "1" for name in (
        "AUTOMATIONS", "ANNOUNCEMENTS", "TEXT_COMMANDS", "AUTOMOD", "AUTOMOD_ENFORCE", "MODERATION", "VOICE",
        "VOICE_PRESENCE", "VOICE_PRESENCE_CAPTURE", "COMMUNITY_SCORECARD", "ANTI_NUKE", "ANTI_NUKE_DRY_RUN",
        *(f"EVENT_STORE_{kind}" for kind in ("CAPTURE", "LIFECYCLE", "CHANNEL_ACTIVITY", "GUILD_METADATA", "POLLS",
                                             "TYPING", "VOICE_STATUS")))}
    return {
        "PATH": "/usr/bin:/bin", "HOME": str(work), "RUST_LOG": "info", "RUST_BACKTRACE": "1", **on,
        "DISCORD_TOKEN": TOKEN, "GUILD_ID": events.GUILD, "DISCORD_GUILD_ID": events.GUILD,
        "DISCORD_APPLICATION_ID": events.APP, "DISCORD_API_BASE": "http://127.0.0.1:8080",
        "DISCORD_GATEWAY_URL": "ws://127.0.0.1:8081", "SSL_CERT_FILE": str(work / "ca.crt"),
        "DATABASE_URL": f"postgres://bot@127.0.0.1:5432/{database}", "TWO_DATABASE_TLS": "local-only",
        "LISTEN_ADDR": f"127.0.0.1:{port}", "TWO_RETENTION_MODE": "execute", "TWO_OWEN_USER_ID": s["owner"],
        "TWO_AUTOMOD_BAD_WORDS": "nitro", "TWO_ONBOARDING_MODE": "session",
        "DISCORD_SESSION_LOOKING_TO_PLAY_CHANNEL_ID": s["looking"], "DISCORD_SESSION_LOBBY_VOICE_CHANNEL_ID": s["lobby"],
        "DISCORD_LANDING_CHANNEL_IDS": s["landing"], "DISCORD_GOODBYE_CHANNEL_IDS": s["goodbye"],
        "DISCORD_TICKET_CATEGORY_ID": s["ticket_category"], "DISCORD_TICKET_STAFF_ROLE_ID": s["staff_role"],
        "DISCORD_TICKET_PANEL_CHANNEL_ID": s["ticket_panel"], "TWO_SELF_ROLE_PANELS": json.dumps(panels),
        "TWO_TEMP_VOICE_GENERATOR_CHANNEL_ID": s["generator"], "TWO_TEMP_VOICE_CATEGORY_ID": s["category"],
        "TWO_TEMP_VOICE_CREATE_COOLDOWN_SECONDS": "0",
    }


def relay(sockets: str):
    """TCP inside the namespace to the Postgres socket outside it."""
    listener = socket.create_server(("127.0.0.1", 5432))

    def pump(source: socket.socket, target: socket.socket):
        try:
            while data := source.recv(65536):
                target.sendall(data)
        except OSError:
            pass
        for end in (source, target):
            try:
                end.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

    def accept():
        while True:
            client = listener.accept()[0]
            server = socket.socket(socket.AF_UNIX)
            server.connect(f"{sockets}/.s.PGSQL.5432")
            threading.Thread(target=pump, args=(client, server), daemon=True).start()
            threading.Thread(target=pump, args=(server, client), daemon=True).start()

    threading.Thread(target=accept, daemon=True).start()


class Replay:
    """One delivery, inside its own namespace."""

    def __init__(self, spec: dict[str, str]):
        self.spec, self.work = spec, Path(spec["work"])
        self.db, self.name = Database(spec["sockets"]), spec["database"]
        run("ip", "link", "set", "lo", "up")
        hosts = self.work / "hosts"
        hosts.write_text("127.0.0.1 localhost discord.com gateway.discord.gg\n")
        run("mount", "--bind", hosts, "/etc/hosts")
        self.world, self.cases, self.names = events.build(int(time.time() * 1000))
        self.world["gateway_url"] = "ws://127.0.0.1:8081"
        self.discord = Discord(self.world)
        serve_rest(self.discord, 8080)
        serve_rest(self.discord, 443, (self.work / "server.crt", self.work / "server.key"))
        relay(spec["sockets"])
        self.gateway = Gateway(8081, self.ready)
        self.bots: list[subprocess.Popen[bytes]] = []
        self.connections: list[tuple[subprocess.Popen[bytes], Connection]] = []
        self.exits: list[str] = []
        self.starting = False

    def ready(self, connection: Connection):
        connection.dispatch("READY", {
            "v": 10, "user": events.BOT_USER, "guilds": [{"id": events.GUILD, "unavailable": True}],
            "session_id": connection.session, "resume_gateway_url": "ws://127.0.0.1:8081", "shard": [0, 1],
            "application": {"id": events.APP, "flags": 8953856}})
        connection.dispatch("GUILD_CREATE", self.world["guild"])

    def start_bot(self):
        number = len(self.bots) + 1
        env = bot_env(9000 + number, self.name, self.work)
        with open(self.work / f"bot{number}.log", "w") as log:
            self.bots.append(subprocess.Popen([self.spec["bot"]], env=env, stdout=log, stderr=log, cwd=self.work))
        self.starting = True
        connection = self.gateway.wait(number)
        # A replacement takes ownership even when it replaces the first of two bots.
        self.owner = connection
        if not self.settle():
            raise RuntimeError(f"startup checkpoint missing for {connection.session}")
        self.starting = False
        time.sleep(1)
        return self.bots[-1], connection

    def stop_bot(self, index: int):
        bot, _ = self.connections[index]
        if bot.poll() is None:
            bot.send_signal(signal.SIGTERM)
        try:
            status = bot.wait(40)
            if status:
                self.exits.append(f"bot {index + 1} exited {status}")
        except subprocess.TimeoutExpired:
            bot.kill()
            raise RuntimeError("the bot did not stop in 40 s") from None

    def saved(self):
        # The newest bot has the lowest shard_id. A bot from before it can have a row too, also after it stopped.
        row = self.db.psql("SELECT session_id, seq FROM gateway_sessions ORDER BY shard_id LIMIT 1", self.name).strip()
        return tuple(row.split("|")) if row else (None, "0")

    def settle(self, timeout: float = 15):
        """Wait for the newest bot. Older bots need not save membership events."""
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            self.alive()  # May replace the owner. Its exit stays in the results.
            session, seq = self.saved()
            if session == self.owner.session and int(seq) >= self.owner.seq:
                return True
            time.sleep(0.02)
        return False

    def quiet(self, roles: bool, members: bool):
        """Let the Discord calls an event started finish before the next event."""
        # Onboarding can wait 30 s for the send lane and 5 s for Discord. Allow time to commit.
        # Concurrent role reactions may wait for the next 30 s recovery sweep.
        # The sweep has a 25 s budget. Leave another 5 s for settlement.
        timeout = 60 if roles else 40 if members else 15
        seen, changed, end = len(self.discord.log), time.monotonic(), time.monotonic() + timeout
        wait = 0.06
        while time.monotonic() - changed < wait and time.monotonic() < end:
            time.sleep(0.02)
            if len(self.discord.log) != seen:
                seen, changed, wait = len(self.discord.log), time.monotonic(), 0.35
        if roles:  # a role change is several calls with gaps; the audit row says when it is over
            time.sleep(1)
        busy = ("SELECT (SELECT count(*) FROM self_role_audit WHERE outcome = 'processing') + "
                "(SELECT count(*) FROM gateway_onboarding_jobs WHERE state IN ('pending', 'running'))")
        while (roles or members) and self.db.psql(busy, self.name).strip() != "0":
            if time.monotonic() >= end:
                pending = self.db.psql(
                    "SELECT source, operation, count(*) FROM self_role_audit "
                    "WHERE outcome = 'processing' GROUP BY source, operation "
                    "UNION ALL SELECT 'onboarding', state, count(*) FROM gateway_onboarding_jobs "
                    "WHERE state IN ('pending', 'running') GROUP BY state", self.name).strip()
                raise RuntimeError(f"work still pending after {timeout} s ({pending})")
            time.sleep(0.1)

    def alive(self):
        """A bot that stops itself is started again, as its container would be."""
        if self.starting:  # the stopped bot keeps its place until the new one is up, and must not count twice
            return
        for index, (bot, _) in enumerate(self.connections):
            if bot.poll() not in (None, 0):
                self.exits.append(f"bot {index + 1} exited {bot.returncode}")
                if len(self.exits) > 5:
                    raise RuntimeError(f"{self.exits[-1]}, five times over; see {self.work}")
                self.connections[index] = self.start_bot()

    def deliver(self):
        kind = self.spec["delivery"]
        double = kind in ("back to back", "real repeat, back to back")
        for _ in range(2 if "two bots" in kind else 1):
            self.connections.append(self.start_bot())

        def send(event: Event, copies=1, roles=False):
            self.discord.happened(*event)
            for _, connection in self.connections:
                sequence = connection.dispatch(*event)
                for _ in range(copies - 1):
                    connection.dispatch(*event, **({"seq": sequence} if kind == "resume" else {}))
            # Batched kinds save the cursor only at their next flush, so do not insist for them. A join must be
            # saved before the leave goes out: nobody is welcomed after they left.
            members = event[0] in ("GUILD_MEMBER_ADD", "GUILD_MEMBER_REMOVE")
            if not self.settle(timeout=15 if members else 0.5) and members:
                raise RuntimeError(f"{event[0]} was not saved in 15 s")
            self.quiet(roles, members)

        if kind == "unknown-fields":
            def dispatch(event: Event) -> int:
                send(event)
                if event[0] in ("MESSAGE_CREATE", "THREAD_CREATE"):
                    # The independent activity writer can lag behind the checkpoint.
                    self.finish()
                return self.owner.seq

            def stored() -> str:
                self.finish()
                self.stop_bot(0)
                if self.exits:
                    raise RuntimeError(str(self.exits))
                return self.db.psql("SELECT event_type, dedup_key FROM event_store", self.name)

            whole_content.check(self.cases, dispatch, stored)
            return

        held = [case for case in self.cases if case.hold]
        for case in held:
            for event in case.before:
                send(event)
        held_at = time.monotonic()
        everything = 2 if double and "real" in kind else 1

        def play(case: events.Case):
            roles = case.name.startswith("role ")
            for event in case.before:
                send(event, everything, roles)
            send(case.event, 2 if kind in ("resume", "back to back") else everything, roles)
            if "real repeat" in kind:
                for event in case.again:
                    send(event, everything, roles)

        for case in self.cases:
            if not case.hold and not case.last:
                play(case)
        time.sleep(max(0, 62 - (time.monotonic() - held_at)))
        for case in held:
            send(case.event, 2 if double or kind == "resume" else 1)
        for case in self.cases:
            if case.last:
                play(case)
        if kind == "restart":
            self.finish()
            self.stop_bot(0)
            self.connections[0] = self.start_bot()
        if kind in ("later", "restart"):
            time.sleep(62)
            for case in self.cases:
                send(case.event, roles=case.name.startswith("role "))
        self.finish()
        # Earlier processes were already accounted for at restart or recovery.
        for index in range(len(self.connections)):
            self.stop_bot(index)

    def finish(self):
        if not self.settle(30):
            raise RuntimeError(f"cursor stuck at {self.saved()}, sent {self.owner.session} sequence {self.owner.seq}")
        before = None
        while (now := self.fingerprint()) != before:  # capture batches land up to five seconds later
            before = now
            time.sleep(6)

    def fingerprint(self):
        rows = self.db.psql("SELECT sum(n_tup_ins + n_tup_upd + n_tup_del) FROM pg_stat_user_tables "
                            "WHERE relname IN ('event_store', 'events', 'gateway_onboarding_jobs')", self.name).strip()
        return rows, len(self.discord.calls)

    def effects(self):
        tables = [t for t in self.db.psql("SELECT tablename FROM pg_tables WHERE schemaname = 'public' ORDER BY 1",
                                          self.name).split() if t not in IGNORED_TABLES]
        dump = self.db.psql("".join(f"SELECT '{t}' || chr(9) || to_jsonb(r)::text FROM \"{t}\" r;\n" for t in tables), self.name)
        found: list[tuple[str, Payload]] = []
        for line in dump.splitlines():
            table, _, row = line.partition("\t")
            found.append((table, fields(expect_object(parse_json(row)))))
        # Every connection opens with its own server snapshot. That is a real event, not a repeat of the one under test.
        for _ in self.bots:
            found.remove(next(f for f in found if f[0] == "event_store" and f[1]["event_type"] == "GUILD_CREATE"))
        for call in self.discord.calls:
            if call["changed"] and not call["path"].startswith("/applications/"):  # commands, published at every start
                found.append((f"Discord {call['method']}", {"path": call["path"], "body": call["body"]}))
        return self.by_case(found)

    def by_case(self, found: list[tuple[str, Payload]]) -> Effects:
        """Group effects by the case whose made-up ids they carry, with ids named and clocks blanked."""
        pattern = re.compile(r"\bu\d{5}\b|\d{17,20}")
        result: defaultdict[str, Counter[str]] = defaultdict(Counter)
        for table, row in found:
            text = json.dumps(row, sort_keys=True)
            owners = {self.names[i].lstrip("@")[:3] for match in pattern.finditer(text)
                      if (i := match[0])
                      and self.names.get(i, "").lstrip("@")[:3].isdigit()}
            kept = {k: v for k, v in row.items() if v is not None and not VOLATILE.search(k)}
            # Hashes first: a run of digits inside one can look like an id.
            shape = re.sub(r"[0-9a-f]{32,}|[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}", "<hash>", json.dumps(kept, sort_keys=True))
            shape = pattern.sub(lambda m: self.names.get(m[0], "<new id>"), shape)
            shape = re.sub(r"\d{4}-\d\d-\d\d[T ][\d:.]+(\+[\d:]+|Z)?", "<time>", shape)
            shape = re.sub(r"<t:\d+", "<t:<time>", shape)
            shape = re.sub(r'"nonce": "?\d{13}"?', '"nonce": "<nonce>"', shape)
            unnamed = next((name for mark, name in UNNAMED.items() if mark in shape or mark in table), "(shared)")
            case = self.cases[int(min(owners)) - 1].name if owners else unnamed
            result[case][f"{table}\t{shape}"] += 1
        return {case: dict(counts) for case, counts in result.items()}


def inside(spec_path: str):
    spec = read_spec(Path(spec_path))
    replay = Replay(spec)
    try:
        replay.deliver()
        outcome: Payload = {"effects": replay.effects(), "exits": replay.exits, "unknown": sorted(replay.discord.unknown)}
    except Exception as error:  # reported by the outer process with the log path
        outcome = {"error": f"{type(error).__name__}: {error}"}
    finally:
        for bot in replay.bots:
            if bot.poll() is None:
                bot.kill()
        (replay.work / "calls.json").write_text(json.dumps(
            {"calls": replay.discord.calls, "log": replay.discord.log}, indent=1))
    Path(spec["result"]).write_text(json.dumps(outcome))
    os._exit(0)


def certificates(work: Path):
    def openssl(*argv: str):
        run("openssl", *argv, cwd=work)
    openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", "/CN=Fixture CA",
            "-keyout", "ca.key", "-out", "ca.crt")
    openssl("req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=discord.com", "-keyout", "server.key", "-out", "server.csr")
    (work / "ext").write_text("subjectAltName=DNS:discord.com\nextendedKeyUsage=serverAuth\n")
    openssl("x509", "-req", "-days", "2", "-in", "server.csr", "-CA", "ca.crt", "-CAkey", "ca.key", "-CAcreateserial",
            "-extfile", "ext", "-out", "server.crt")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bot", required=True, type=Path)
    parser.add_argument("--label", required=True)
    parser.add_argument("--source", type=Path, default=ROOT, help="checkout whose migrations build the database")
    parser.add_argument("--work", required=True, type=Path, help="scratch folder; removed unless --keep")
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--rounds", type=int, default=1)
    parser.add_argument("--jobs", type=int, default=5)
    parser.add_argument("--deliveries", help="comma-free list separated by ;", default=";".join(DELIVERIES))
    parser.add_argument("--keep", action="store_true")
    class Args(argparse.Namespace):
        bot: Path
        label: str
        source: Path
        work: Path
        out: Path
        rounds: int
        jobs: int
        deliveries: str
        keep: bool

    args = parser.parse_args(namespace=Args())

    args.work.mkdir(parents=True, exist_ok=True)
    sockets = Path(tempfile.mkdtemp(prefix="x3464-"))  # socket paths have a 107 byte limit
    db = Database(sockets)
    db.start(args.work / "pg")
    try:
        db.template(args.source.resolve())
        certificates(args.work)
        jobs = [(d, r) for r in range(1, args.rounds + 1) for d in args.deliveries.split(";")]

        def one(job: tuple[str, int]) -> Payload:
            delivery, round_number = job
            slug = re.sub(r"\W+", "_", f"run {args.label} {delivery} {round_number}")
            work = args.work / slug
            work.mkdir()
            for name in ("ca.crt", "server.crt", "server.key"):
                shutil.copy(args.work / name, work)
            db.psql(f"CREATE DATABASE {slug.lower()} TEMPLATE base")
            spec = {"work": str(work), "sockets": str(sockets), "database": slug.lower(), "delivery": delivery,
                    "bot": str(args.bot.resolve()), "result": str(work / "result.json")}
            (work / "spec.json").write_text(json.dumps(spec))
            done = subprocess.run(["unshare", "-Urnm", sys.executable, __file__, "--inside", str(work / "spec.json")],
                                  capture_output=True, text=True)
            result = work / "result.json"
            outcome = fields(expect_object(parse_json(result.read_text()))) if result.exists() else {"error": done.stderr[-2000:]}
            print(f"{args.label}: {delivery} (round {round_number}): {outcome.get('error') or outcome.get('exits') or 'ok'}", flush=True)
            return {"delivery": delivery, "round": round_number, **outcome}

        # One database can be cloned at a time; the runs themselves overlap.
        with ThreadPoolExecutor(args.jobs) as pool:
            runs = list(pool.map(one, jobs))
        args.out.write_text(json.dumps({"label": args.label, "runs": runs}, indent=1, sort_keys=True) + "\n")
    finally:
        subprocess.run([str(PG / "pg_ctl"), "-D", str(args.work / "pg"), "-m", "immediate", "stop"], capture_output=True)
        shutil.rmtree(sockets, ignore_errors=True)
        if not args.keep:
            shutil.rmtree(args.work, ignore_errors=True)
    return 1 if any("error" in r for r in runs) else 0


if __name__ == "__main__":
    if sys.argv[1:2] == ["--inside"]:
        inside(sys.argv[2])
    sys.exit(main())
