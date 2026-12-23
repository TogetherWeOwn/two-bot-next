#!/usr/bin/env python3
"""Count every database exchange the real bot makes, per event, until all work has drained.

  measure.py run --bot BINARY --shape each|paced|burst|idle --out FILE [--idle-seconds N]
  measure.py compare FILE FILE               same saved rows and same Discord calls?
  measure.py summarize --out FILE FILE...    the published results.json and the largest possible cut

`run` starts a private PostgreSQL 18, a made-up Discord and the unmodified bot in a network
namespace with no outside access. It needs Linux with unprivileged namespaces, util-linux 2.39+,
PostgreSQL 18 in $PGBIN (default /usr/lib/postgresql/18/bin), openssl and Python 3.12. The database lives in
$PGDATA (default $WORK/pg). Put it on a tmpfs if PostgreSQL reports "unexpected data beyond EOF".
"""

import argparse
import asyncio
import json
import os
import re
import signal
import subprocess
import sys
import time
from collections import Counter
from pathlib import Path

from fake_discord import APP, COMMANDS, GUILD, MEMBERS, ROOT, TEXT, TEXT2, TOKEN, VOICE, VOICE2, Discord, member, now, user
from wire import Wire

WORK = Path(os.environ.get("WORK", ROOT / "target/experiment-3455")).resolve()
PGBIN = Path(os.environ.get("PGBIN", "/usr/lib/postgresql/18/bin"))
PGDATA = Path(os.environ.get("PGDATA", WORK / "pg")).resolve()
PGPORT = 5499
SETTLE, DRAIN = 12.0, 8.0
WAVE = 48  # Below DISPATCH_BACKLOG (64) in crates/bot/src/dispatch.rs. The bot stops when more events are waiting.

# wrangler.toml [env.production.vars], plus the switches production sets outside the repository.
SETTINGS = {
    "TWO_GUILD_NAME": "TogetherWeOwn", "TWO_RETENTION_MODE": "execute", "V12_EFFECTIVE_AT": "2026-12-02T10:21:42Z",
    "TWO_HOME_RANK_ROLE_IDS": "prospect=1144789677057003636,member=1078755185423286372,"
    "soldier=1078755880343965777,veteran=1078755949814231160,legend=1078756016071659605",
    "TWO_VOICE": "1", "TWO_VOICE_PRESENCE": "1", "TWO_COMMUNITY_SCORECARD": "1",
}
CAPTURE = ("TWO_EVENT_STORE_CAPTURE", "TWO_EVENT_STORE_LIFECYCLE", "TWO_EVENT_STORE_CHANNEL_ACTIVITY",
           "TWO_EVENT_STORE_GUILD_METADATA", "TWO_EVENT_STORE_POLLS", "TWO_EVENT_STORE_TYPING",
           "TWO_EVENT_STORE_VOICE_STATUS", "TWO_VOICE_PRESENCE_CAPTURE")


def psql(sql, db="postgres", *extra):
    return subprocess.run([PGBIN / "psql", "-h127.0.0.1", f"-p{PGPORT}", "-Ubot", "-XAtq", "-v", "ON_ERROR_STOP=1",
                           *extra, "-d", db, *(["-c", sql] if sql else [])],
                          check=True, capture_output=True, text=True).stdout


def database():
    """A cluster with one migrated template database. Built once, copied for every run."""
    if not (PGDATA / "PG_VERSION").exists():
        subprocess.run([PGBIN / "initdb", "-D", PGDATA, "-Ubot", "--auth=trust", "--no-sync"], check=True, capture_output=True)
    subprocess.run([PGBIN / "pg_ctl", "-D", PGDATA, "-w", "-l", WORK / "pg.log", "-o",
                    f"-p {PGPORT} -h 127.0.0.1 -k '' -c fsync=off -c max_connections=100", "start"],
                   check=True, capture_output=True)
    if psql("SELECT count(*) FROM pg_database WHERE datname = 'migrated'").strip() == "0":
        psql("CREATE DATABASE building")
        # The bot's own chain first, then the store's, as the deploy and pipeline_capture_bench.rs apply them.
        chains = [ROOT / "crates/cutover/migrations", ROOT / "crates/store/migrations"]
        for path in [path for chain in chains for path in sorted(chain.glob("[0-9]*.sql"))]:
            whole = [] if path.read_text().startswith("-- no-transaction") else ["--single-transaction"]
            psql(None, "building", *whole, "-f", str(path))
        psql(None, "building", "-f", str(ROOT / "sql/web_v1.sql"))
        psql("ALTER DATABASE building RENAME TO migrated")
    psql("DROP DATABASE IF EXISTS run")
    psql("CREATE DATABASE run TEMPLATE migrated")


def certificates():
    """A throwaway authority and a certificate for discord.com, trusted by the bot under test only."""
    def openssl(*args):
        subprocess.run(["openssl", *args], check=True, capture_output=True, cwd=WORK)

    key = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes"]
    (WORK / "san").write_text("subjectAltName=DNS:discord.com\n")
    openssl("req", "-x509", *key, "-days", "2", "-subj", "/CN=made-up authority", "-keyout", "ca.key", "-out", "ca.crt")
    openssl("req", *key, "-subj", "/CN=discord.com", "-keyout", "discord.key", "-out", "discord.csr")
    openssl("x509", "-req", "-in", "discord.csr", "-CA", "ca.crt", "-CAkey", "ca.key", "-CAcreateserial", "-days", "2",
            "-extfile", "san", "-out", "discord.crt")


def message(uid, channel, mid, text="made-up message for the experiment", **extra):
    return {"guild_id": GUILD, "id": str(mid), "channel_id": channel, "author": user(uid),
            "member": {k: v for k, v in member(uid).items() if k != "user"}, "timestamp": now(), "edited_timestamp": None,
            "type": 0, "content": text, "attachments": [], "embeds": [], "mentions": [], "mention_roles": [],
            "mention_everyone": False, "pinned": False, "tts": False, **extra}


def voice(uid, channel):
    return {"guild_id": GUILD, "user_id": uid, "channel_id": channel, "session_id": f"voice-{uid}", "deaf": False,
            "mute": False, "self_deaf": False, "self_mute": False, "self_video": False, "suppress": False,
            "request_to_speak_timestamp": None, "member": member(uid)}


def presence(uid, status="online"):
    return {"guild_id": GUILD, "user": {"id": uid}, "status": status, "client_status": {"desktop": status}, "activities": []}


def command(name, iid, uid):
    return {"id": str(iid), "application_id": APP, "type": 2, "token": f"made-up-{iid}", "version": 1, "guild_id": GUILD,
            "channel": {"id": TEXT, "type": 0, "name": "text"}, "channel_id": TEXT, "locale": "en-US",
            "attachment_size_limit": 10485760, "authorizing_integration_owners": {"0": GUILD}, "entitlements": [],
            "app_permissions": "2147483647", "member": {**member(uid), "permissions": "3072"},
            "data": {"id": COMMANDS[name], "name": name, "type": 1, "options": []}}


def snowflake(n):
    """A made-up ID stamped with the current time, which the bot reads back out of interactions."""
    return (int(time.time() * 1000) - 1420070400000 << 22) | (n & 0xFFFFF)


def each_kind(first, talker, joiner):
    """One event at a time, one row per kind. The name is what the report shows."""
    yield "voice join", "VOICE_STATE_UPDATE", voice(talker, VOICE)
    mid = snowflake(1)
    yield "message, first by this member", "MESSAGE_CREATE", message(first, TEXT, mid)
    yield "message, again within a minute", "MESSAGE_CREATE", message(first, TEXT, snowflake(2))
    yield "message by a bot", "MESSAGE_CREATE", message("999", TEXT, snowflake(3)) | {"author": user("999", True)}
    edited = message(first, TEXT, mid)
    yield "message edit", "MESSAGE_UPDATE", edited | {"edited_timestamp": now()}
    yield "message delete", "MESSAGE_DELETE", {"guild_id": GUILD, "id": edited["id"], "channel_id": TEXT}
    yield "reaction", "MESSAGE_REACTION_ADD", {"guild_id": GUILD, "user_id": first, "channel_id": TEXT, "message_id": edited["id"],
                                               "emoji": {"id": None, "name": "x"}, "member": member(first), "burst": False,
                                               "burst_colors": [], "type": 0}
    yield "typing", "TYPING_START", {"guild_id": GUILD, "user_id": first, "channel_id": TEXT, "timestamp": int(time.time()),
                                     "member": member(first)}
    yield "presence", "PRESENCE_UPDATE", presence(first)
    yield "voice move", "VOICE_STATE_UPDATE", voice(talker, VOICE2)
    yield "member join", "GUILD_MEMBER_ADD", {**member(joiner, joined=now()), "guild_id": GUILD}
    yield "member update", "GUILD_MEMBER_UPDATE", {**member(joiner, ["11"], joined=now()), "guild_id": GUILD}
    yield "member leave", "GUILD_MEMBER_REMOVE", {"guild_id": GUILD, "user": user(joiner)}
    for name in ("rank", "leaderboard", "privacy", "help"):
        yield f"/{name}", "INTERACTION_CREATE", command(name, snowflake(4), first)
    yield "voice leave, over a minute", "VOICE_STATE_UPDATE", voice(talker, None)


def mixed(seconds=30):
    """The repository's own replay mix: crates/bot/examples/pipeline_capture_bench.rs, 32 events a second."""
    base = snowflake(0)
    for second in range(seconds):
        ids = [base + second * 100 + slot for slot in range(20)]
        for slot in range(32):
            if slot < 18:
                index = 18 * second + slot
                yield "MESSAGE_CREATE", message(MEMBERS[index % 107], [TEXT, TEXT2][index % 2], ids[slot])
            elif slot < 20:
                index = 18 * second + slot - 15
                uid, channel = MEMBERS[index % 107], [TEXT, TEXT2][index % 2]
                if slot == 18:
                    yield "MESSAGE_UPDATE", message(uid, channel, ids[3], "edited") | {"edited_timestamp": now()}
                else:
                    yield "MESSAGE_DELETE", {"guild_id": GUILD, "id": str(ids[4]), "channel_id": channel}
            elif slot < 30:
                index = 10 * second + slot - 20
                yield "VOICE_STATE_UPDATE", voice(MEMBERS[index % 107], VOICE if index // 107 % 2 == 0 else None)
            elif slot == 30:
                yield "PRESENCE_UPDATE", presence(MEMBERS[second])
            elif second % 2 == 0:
                yield "GUILD_MEMBER_UPDATE", {**member(MEMBERS[second], ["11"]), "guild_id": GUILD}
            else:
                yield "GUILD_MEMBER_ADD", {**member(str(300000 + second), joined=now()), "guild_id": GUILD}


def label(sql):
    return re.sub(r"\$\d+", "?", sql)[:110]


def saves(done):
    """When each event's progress was committed: the COMMIT after a statement that writes gateway_sessions."""
    writing, times = set(), []
    for e in done:
        if e.sql.startswith(("WITH gateway_funnel_input", "INSERT INTO gateway_sessions")):
            writing.add(e.conn)
        elif e.sql in ("COMMIT", "ROLLBACK") and e.conn in writing:
            writing.discard(e.conn)
            if e.sql == "COMMIT":
                times.append(e.at)
    return times


def alone(sent, saved):
    """Events that arrived after the bot had already saved the one before. No other event was there to share a
    commit with, so each needs its own, however the bot is written, unless it holds the event back."""
    if len(sent) != len(saved):
        sys.exit(f"{len(sent)} events should have been saved one by one, but {len(saved)} commits saved progress")
    return sum(i == 0 or saved[i - 1] <= at for i, at in enumerate(sent))


# What a pooled connection was used for, by the first pattern its statements match.
WORK_KINDS = {
    "save progress, messages and voice": "gateway_funnel_input",
    "save progress, other events": "INSERT INTO gateway_sessions",
    "community facts": "INTO community_facts",
    "XP": "xp_cooldowns|xp_awards",
    "scheduled event voice time": "event_voice_presence|event_voice_channels",
    "captured rows, flushed in batches": "WITH batch AS|WITH attributed AS",
    "join and leave jobs": "gateway_onboarding_jobs",
}


def work(done):
    """Exchanges per kind of work. SQLx pings when it takes a connection and again when it returns it, so one use
    runs from a ping to the next ping that follows a statement."""
    uses, totals = {}, {}

    def close(conn):
        use = uses.pop(conn)
        sql = "\n".join(e.sql for e in use)
        name = next((name for name, pattern in WORK_KINDS.items() if re.search(pattern, sql)), "everything else")
        total = totals.setdefault(name, {"uses": 0, "exchanges": 0})
        total["uses"] += 1
        total["exchanges"] += len(use)

    for e in done:
        use = uses.setdefault(e.conn, [])
        use.append(e)
        if e.kind == "ping" and len({x.kind for x in use}) > 1:
            close(e.conn)
    for conn in list(uses):
        close(conn)
    return dict(sorted(totals.items(), key=lambda item: -item[1]["exchanges"]))


async def quiet(wire, gap=0.4, limit=20.0):
    """Wait until nothing is in flight and nothing new finished for `gap` seconds."""
    until, seen = time.monotonic() + limit, -1
    while time.monotonic() < until:
        if wire.open <= 0 and len(wire.done) == seen:
            return
        seen = len(wire.done)
        await asyncio.sleep(gap)


async def run(args):
    WORK.mkdir(parents=True, exist_ok=True)
    database()
    wire, discord = Wire(PGPORT), Discord()
    port = await wire.start()
    certificates()
    await discord.start((WORK / "discord.crt", WORK / "discord.key"))
    env = {"PATH": "/usr/bin", "RUST_LOG": "info", "LISTEN_ADDR": "127.0.0.1:0", "GUILD_ID": GUILD, "DISCORD_TOKEN": TOKEN,
           "DISCORD_APPLICATION_ID": APP, "DISCORD_GATEWAY_URL": discord.ws_url, "DISCORD_API_BASE": discord.rest_url,
           "DATABASE_URL": f"postgres://bot@127.0.0.1:{port}/run?sslmode=disable", "TWO_DATABASE_TLS": "local-only",
           "SSL_CERT_FILE": str(WORK / "ca.crt"), **SETTINGS, **dict.fromkeys(CAPTURE, "1")}
    log = open(Path(args.out).with_suffix(".log"), "wb")
    bot = await asyncio.create_subprocess_exec(args.bot, env=env, stdout=log, stderr=log)
    try:
        await asyncio.wait_for(discord.ready.wait(), 60)
        await asyncio.sleep(SETTLE)
        boot, calls_before = len(wire.done), len(discord.calls)
        kinds, events, sent_at, started = [], 0, [], time.monotonic()

        async def send(kind, data):
            nonlocal events
            events += 1
            if kind not in ("PRESENCE_UPDATE", "TYPING_START"):  # Buffered in memory and saved with a later event.
                sent_at.append(time.monotonic())
            await discord.send(kind, data)

        async def one_event(name, kind, data, wait):
            await quiet(wire)
            mark, calls = len(wire.done), len(discord.calls)
            await send(kind, data)
            await asyncio.sleep(wait)
            await quiet(wire)
            kinds.append({"event": name, "exchanges": [[e.kind, label(e.sql)] for e in wire.done[mark:]],
                          "discord_calls": len(discord.calls) - calls})

        if args.shape == "each":
            # The first pass prepares statements on the pool's connections. Only the second is reported.
            # It then waits past the five-second capture flush, so background writes land on their own event.
            for members, wait in (((MEMBERS[0], MEMBERS[9], "200000"), 1.0), ((MEMBERS[1], MEMBERS[8], "200001"), 6.0)):
                joined = time.monotonic()
                for name, kind, data in each_kind(*members):
                    if name.startswith("voice leave"):
                        await asyncio.sleep(max(0.0, 62 - (time.monotonic() - joined)))
                    await one_event(name, kind, data, wait)
        elif args.shape == "idle":
            await asyncio.sleep(args.idle_seconds)
        else:
            for index, (kind, data) in enumerate(mixed()):
                if args.shape == "paced":
                    await asyncio.sleep(max(0.0, started + index / 32 - time.monotonic()))
                elif index % WAVE == 0:
                    await quiet(wire)
                await send(kind, data)
        sent = time.monotonic() - started
        await quiet(wire, 1.0, 180)
        await asyncio.sleep(DRAIN)
        await quiet(wire)
        counted = time.monotonic() - started
        bot.send_signal(signal.SIGTERM)
        code = await asyncio.wait_for(bot.wait(), 60)
        await asyncio.sleep(0.3)
    except ConnectionError:
        sys.exit(f"the bot stopped before the run ended. The reason is in {log.name}")
    finally:
        if bot.returncode is None:
            bot.kill()
        log.close()
    saved = psql("SELECT seq FROM gateway_sessions", "run").strip()
    if saved != str(discord.sequence) and args.shape != "idle":
        sys.exit(f"the bot saved sequence {saved or 'nothing'}, but Discord sent {discord.sequence}")
    done = wire.done[boot:]
    report = {
        "shape": args.shape, "events": events, "exit_code": code,
        "seconds_sending": round(sent, 1), "seconds_counted": round(counted, 1), "boot_exchanges": boot,
        "exchanges": len(done), "failed": sum(e.failed for e in done),
        "saved_one_by_one": len(sent_at),
        "arrived_alone": len(sent_at) if args.shape == "each" else alone(sent_at, saves(done)),
        "sent_before_last_answer": sum(not e.alone for e in done),
        "kinds": dict(Counter(e.kind for e in done)), "work": work(done), "statements": Counter(label(e.sql) for e in done).most_common(),
        "each": kinds[len(kinds) // 2:], "rows": rows(), "unknown_routes": sorted(discord.unknown),
        "discord_calls": calls_made(discord.calls[calls_before:]),
    }
    Path(args.out).write_text(json.dumps(report, indent=1) + "\n")
    print(f"{args.shape}: {events} events, {len(done)} exchanges, {report['failed']} failed, "
          f"{report['arrived_alone']} of {len(sent_at)} saved events arrived alone")


# Values that differ between two runs of the same bot: clocks, generated keys and anything derived from them.
STAMP = re.compile(r"durationSeconds\W+\d+|ws://127\.0\.0\.1:\d+|"
                   r"\d{4}-\d\d-\d\d[T ]\d\d:\d\d:\d\d(\.\d+)?(Z|[+-]\d\d(:\d\d)?)?|\b\d{17,}\b|\b1[78]\d{8}(\d{3})?\b|\b[0-9a-f]{32,}\b|"
                   r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}")


def rows():
    """Every saved row as text with clocks and generated keys masked, counted."""
    tables = psql("SELECT format('%I', c.relname) FROM pg_class c WHERE relkind IN ('r', 'p') AND NOT relispartition "
                  "AND relnamespace = 'public'::regnamespace AND relname NOT LIKE '%migrations' ORDER BY 1", "run").split()
    out = {}
    for table in tables:
        found = Counter(STAMP.sub("*", row) for row in psql(f"SELECT to_jsonb(t) - 'id' FROM {table} t", "run").splitlines())
        if found:
            out[table] = dict(sorted(found.items()))
    return out


def calls_made(calls):
    return dict(sorted(Counter(STAMP.sub("*", f"{method} {path} {json.dumps(body, sort_keys=True)}")
                               for _, method, path, body in calls).items()))


def compare(args):
    left, right = (json.loads(Path(path).read_text()) for path in args.files)
    differences = []
    for part in ("rows", "discord_calls"):
        a, b = left[part], right[part]
        for key in sorted(a.keys() | b.keys()):
            if a.get(key) != b.get(key):
                differences.append(f"{part} {key}: {a.get(key)!r:.600} / {b.get(key)!r:.600}")
    print("\n".join(differences) or f"same: {sum(sum(t.values()) for t in left['rows'].values())} rows, "
          f"{sum(left['discord_calls'].values())} Discord calls")
    print(f"exchanges {left['exchanges']} -> {right['exchanges']}")
    sys.exit(bool(differences))


def summarize(args):
    """Drop the saved rows, keep the counts, and set what a 99% cut allows against what must stay."""
    runs = []
    for path in args.files:
        run = json.loads(Path(path).read_text())
        run["saved_rows"] = {table: sum(found.values()) for table, found in run.pop("rows").items()}
        run["discord_calls"] = sum(run["discord_calls"].values())
        events, total, kept = run["events"], run["exchanges"], run["arrived_alone"]
        if run["shape"] == "each":  # Only the second pass is reported. Typing and presence are saved with a later event.
            each = run["each"]
            events, total = len(each), sum(len(kind["exchanges"]) for kind in each)
            kept = sum(kind["event"] not in ("typing", "presence") for kind in each)
            run["each"] = {kind["event"]: len(kind["exchanges"]) for kind in each}
        run["result"] = {"events": events, "exchanges": total}
        if events:
            run["result"] |= {"per_event": round(total / events, 2), "allowed_after_99_percent_cut": round(total / 100),
                              "must_keep_at_least": kept, "largest_cut_percent": round(100 - 100 * kept / total, 1),
                              "largest_cut_percent_with_separate_commit": round(100 - 200 * kept / total, 1)}
        runs.append({"run": Path(path).stem, **run})
        print(Path(path).stem, run["result"])
    Path(args.out).write_text("[\n" + ",\n".join(map(json.dumps, runs)) + "\n]\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(required=True)
    one = commands.add_parser("run")
    one.add_argument("--bot", required=True)
    one.add_argument("--shape", required=True, choices=["each", "paced", "burst", "idle"])
    one.add_argument("--out", required=True)
    one.add_argument("--idle-seconds", type=float, default=30)
    one.set_defaults(go=run)
    two = commands.add_parser("compare")
    two.add_argument("files", nargs=2)
    two.set_defaults(go=compare)
    three = commands.add_parser("summarize")
    three.add_argument("--out", required=True)
    three.add_argument("files", nargs="+")
    three.set_defaults(go=summarize)
    args = parser.parse_args()
    if args.go is not run:
        return args.go(args)
    if "EXPERIMENT_ISOLATED" not in os.environ:
        WORK.mkdir(parents=True, exist_ok=True)
        (WORK / "hosts").write_text("127.0.0.1 localhost discord.com\n")
        inside = 'ip link set lo up && mount --bind "$1" /etc/hosts && shift && exec "$@"'
        os.execvpe("unshare", ["unshare", "--map-current-user", "--keep-caps", "--net", "--mount", "bash", "-c", inside, "-",
                               str(WORK / "hosts"), sys.executable, *sys.argv], {**os.environ, "EXPERIMENT_ISOLATED": "1"})
    try:
        asyncio.run(run(args))
    finally:
        subprocess.run([PGBIN / "pg_ctl", "-D", PGDATA, "-m", "fast", "-w", "stop"], capture_output=True)


if __name__ == "__main__":
    main()
