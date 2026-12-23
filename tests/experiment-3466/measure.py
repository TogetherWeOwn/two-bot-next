"""Measure what an idle bot costs, for two or more bot binaries over the same window.

    python3 measure.py --bot main=PATH --bot new=PATH --pods 5 --window 3600 --out result.json

Every pod is one bot plus its own fixture (see fixture.py) in a private network
namespace. All pods idle through the same wall-clock window, so each build sees
the same server noise. CPU is the bot container's own cgroup counter, memory is
the bot's own /proc entry, and network is the pod's `lo` counter.
"""

import argparse
import base64
import contextlib
import fcntl
import hashlib
import json
import os
import re
import secrets
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
POSTGRES = "postgres@sha256:64c8b0d31e4ab6ea665e8426ea406a94bf52de3c05b3a4a8bf713704eefa9328"
PYTHON = "python@sha256:44cf1793efa7c7a476bb0f2cff81443f4a072c90c1cb127e2924933daa3e8c64"
RUNTIME = "gcr.io/distroless/base-nossl-debian13@sha256:4006ac92504be607b70de01d1f64f38288c69fcd8faa820f6d3aed266ea32ac5"
LIBGCC = "/usr/lib/x86_64-linux-gnu/libgcc_s.so.1"
MEMBERS = 800


def constant(name):
    source = (ROOT / "crates/core/src/backup/guild_config.rs").read_text()
    return re.search(rf'pub const {name}: &str = "(\d+)";', source)[1]


GUILD, APP = constant("LIVE_GUILD_ID"), constant("LIVE_BOT_APPLICATION_ID")
CREATOR = "910000000000000012"
TOKEN = base64.b64encode(APP.encode()).decode().rstrip("=") + ".synthetic.synthetic-token"
RANKS = ("prospect", "member", "soldier", "veteran", "legend")

ENV = {
    "DISCORD_TOKEN": TOKEN, "GUILD_ID": GUILD, "TWO_DATABASE_TLS": "local-only",
    "DISCORD_GATEWAY_URL": "ws://127.0.0.1:9999", "DISCORD_API_BASE": "http://127.0.0.1:8081",
    "LISTEN_ADDR": "0.0.0.0:8080", "LOG_FORMAT": "json", "TWO_RETENTION_MODE": "execute",
    "TWO_VOICE": "1", "TWO_VOICE_PRESENCE": "1", "TWO_TEMP_VOICE_GENERATOR_CHANNEL_ID": CREATOR,
    "TWO_HOME_RANK_ROLE_IDS": ",".join(f"{name}={930000000000000000 + i}" for i, name in enumerate(RANKS)),
    "TWO_MUSIC_ENABLED": "1", "MUSIC_CONTROL_HMAC": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
}

SEED = f"""
INSERT INTO members (guild_id, member_id, joined_at, first_message_at, last_active_at)
SELECT '{GUILD}', (920000000000000000 + i)::text, '2026-01-01', '2026-01-02', now() FROM generate_series(1, {MEMBERS} - 1) i;
UPDATE members SET joined_at = w.at::timestamptz + interval '1 hour' FROM (VALUES
{{raids}}) w(member, at) WHERE member_id = w.member;
INSERT INTO voice_creators (guild_id, channel_id) VALUES ('{GUILD}', '{CREATOR}');
"""


def seed():
    source = (ROOT / "crates/core/src/community_snapshots.rs").read_text()
    table = source.split("RAID_ANOMALIES: ", 1)[1].split("];", 1)[0]
    starts = re.findall(r'start: "([^"]+)"', table)
    return SEED.format(raids=",\n".join(f"('{920000000000000001 + i}', '{at}')" for i, at in enumerate(starts)))


def run(*argv, data=None, timeout=120, check=True):
    done = subprocess.run(argv, input=data, capture_output=True, timeout=timeout, check=False)
    if check and done.returncode:
        raise RuntimeError(f"{' '.join(argv[:4])} exited {done.returncode}: {done.stderr.decode()[-1500:]}")
    return done.stdout.decode()


def container(cleanup, name, image, *command, options=()):
    ident = run("docker", "create", "--pull=never", "--name", name, *options, image, *command).strip()
    cleanup.callback(run, "docker", "rm", "--force", "--volumes", ident)
    run("docker", "start", ident)
    return ident


class Database:
    def __init__(self, cleanup, work, prefix, bot):
        self.name = prefix + "-pg"
        self.sockets = work / "pg"
        self.sockets.mkdir()
        self.sockets.chmod(0o777)
        container(cleanup, self.name, POSTGRES, "-c", "max_connections=400", "-c", "listen_addresses=", options=[
            "--network", "none", "-e", "POSTGRES_HOST_AUTH_METHOD=trust", "-v", f"{self.sockets}:/var/run/postgresql"])
        cleanup.callback(run, "docker", "exec", self.name, "chown", str(os.getuid()), "/var/run/postgresql")
        for _ in range(200):
            if (self.sockets / ".s.PGSQL.5432").exists() and "1" in run(
                    "docker", "exec", self.name, "psql", "-XAtqU", "postgres", "-c", "SELECT 1", check=False):
                logs = run("docker", "logs", self.name)
                if "init process complete" in logs:
                    break
            time.sleep(0.2)
        self.psql("CREATE DATABASE template_bot", "postgres")
        for crate in ("store", "cutover"):
            for path in sorted((ROOT / "crates" / crate / "migrations").glob("*.sql")):
                self.psql(f"BEGIN;\n{path.read_text()}\nCOMMIT;", "template_bot")
        self.psql((ROOT / "sql/web_v1.sql").read_text(), "template_bot")
        self.psql(seed(), "template_bot")
        plan = run("docker", "run", "--rm", "--pull=never", "--network", "none", "--entrypoint", "/bot", "-v", f"{bot}:/bot:ro",
                   "-v", f"{LIBGCC}:{LIBGCC}:ro", RUNTIME, "db", "roles", "plan")
        for ledger in ("_sqlx_migrations", "_two_bot_migrations"):
            self.psql(f"CREATE TABLE {ledger} (version bigint PRIMARY KEY, description text NOT NULL, installed_on timestamptz"
                      " NOT NULL DEFAULT now(), success boolean NOT NULL, checksum bytea NOT NULL, execution_time bigint NOT NULL)",
                      "template_bot")
        self.psql(plan, "template_bot")
        self.psql("CREATE ROLE fixture_bot LOGIN; GRANT two_bot_runtime TO fixture_bot", "template_bot")

    def psql(self, text, database):
        return run("docker", "exec", "-i", self.name, "psql", "-XAtq", "-v", "ON_ERROR_STOP=1", "-U", "postgres",
                   "-d", database, data=text.encode())


class Pod:
    def __init__(self, cleanup, work, prefix, database, build, binary, index, cpu, extra):
        self.build, self.index = build, index
        name = f"{prefix}-{build}-{index}"
        self.work = work / f"{build}-{index}"
        self.work.mkdir()
        self.database = db = f"pod_{build}_{index}".replace("-", "_")
        database.psql(f"CREATE DATABASE {db} TEMPLATE template_bot", "postgres")
        self.fixture = container(cleanup, name + "-fixture", PYTHON, "python3", "-I", "/fixture.py", options=[
            "--network", "none", "-v", f"{HERE / 'fixture.py'}:/fixture.py:ro", "-v", f"{self.work}:/work",
            "-v", f"{database.sockets}:/pg", "--add-host", "discord.com:127.0.0.1",
            "-e", f"FIXTURE_GUILD={GUILD}", "-e", f"FIXTURE_APP={APP}", "-e", f"FIXTURE_MEMBERS={MEMBERS}", *extra["fixture"]])
        for _ in range(100):
            if (self.work / "control").exists():
                break
            time.sleep(0.1)
        env = {**ENV, "DATABASE_URL": f"postgres://fixture_bot@127.0.0.1:5432/{db}?sslmode=disable", **extra["env"]}
        began = time.monotonic()
        self.bot = container(cleanup, name, RUNTIME, options=[
            "--network", f"container:{self.fixture}", "--cpuset-cpus", str(cpu), "--memory", "256m", "--no-healthcheck", *extra["limit"],
            "--user", f"{os.getuid()}:{os.getgid()}", "--entrypoint", "/bot", "-v", f"{binary}:/bot:ro",
            "-v", f"{LIBGCC}:{LIBGCC}:ro",
            *(part for key, value in env.items() for part in ("-e", f"{key}={value}"))])
        self.pid = int(run("docker", "inspect", "-f", "{{.State.Pid}}", self.bot))
        if not self.pid:
            raise RuntimeError(f"{name} exited at boot:\n{self.logs()[-6000:]}")
        self.cgroup = Path("/sys/fs/cgroup") / Path(f"/proc/{self.pid}/cgroup").read_text().strip().split("::/")[1]
        while True:
            with contextlib.suppress(Exception):
                if self.ask(do="get", path="/readyz")["status"] == 200:
                    break
            if time.monotonic() - began > 90:
                raise RuntimeError(f"{name} never became ready:\n{self.logs()[-6000:]}")
            time.sleep(0.02)
        self.ready_seconds = time.monotonic() - began

    def ask(self, **request):
        with socket.socket(socket.AF_UNIX) as link:
            link.settimeout(60)
            link.connect(str(self.work / "control"))
            link.sendall(json.dumps(request).encode() + b"\n")
            answer = link.makefile().readline()
        if not answer:
            raise RuntimeError(f"the fixture of {self.build} {self.index} failed on {request}:\n"
                               f"{self.logs(self.fixture)[-3000:]}\n{self.logs()[-3000:]}")
        return json.loads(answer)

    def logs(self, container=None):
        done = subprocess.run(["docker", "logs", container or self.bot], capture_output=True, check=False)
        return (done.stdout + done.stderr).decode()

    def sample(self):
        text = Path(f"/proc/{self.pid}/smaps_rollup").read_text()
        field = lambda key: int(re.search(rf"^{key}: +(\d+)", text, re.M)[1])
        stat = (self.cgroup / "cpu.stat").read_text()
        return {"rss_kib": field("Rss"), "anon_kib": field("Anonymous"), "swap_kib": field("Swap"),
                "cpu_us": int(re.search(r"^usage_usec (\d+)", stat, re.M)[1]),
                "user_us": int(re.search(r"^user_usec (\d+)", stat, re.M)[1]),
                "stall_us": int(re.search(r"^some .*total=(\d+)", (self.cgroup / "memory.pressure").read_text(), re.M)[1]),
                "cgroup_kib": int((self.cgroup / "memory.current").read_text()) // 1024}

    def snapshot(self):
        switches = 0
        for task in Path(f"/proc/{self.pid}/task").iterdir():
            with contextlib.suppress(OSError):
                switches += sum(int(n) for n in re.findall(r"ctxt_switches:\s+(\d+)", (task / "status").read_text()))
        threads = len(list(Path(f"/proc/{self.pid}/task").iterdir()))
        return {"switches": switches, "threads": threads, **self.sample(),
                **self.ask(do="snapshot")}


def difference(before, after):
    keys = set(before) | set(after)
    out = {key: after.get(key, 0) - before.get(key, 0) for key in sorted(keys)}
    return {key: value for key, value in out.items() if value}


def window_row(pod, before, after, memory):
    seconds = after["at"] - before["at"]
    count = difference(before["count"], after["count"])
    per_sample = lambda key: [b[key] - a[key] for a, b in zip([before, *memory], memory)]
    return {
        "build": pod.build, "pod": pod.index, "seconds": round(seconds, 3), "ready_seconds": round(pod.ready_seconds, 3),
        "cpu_us": after["cpu_us"] - before["cpu_us"], "user_us": after["user_us"] - before["user_us"], "switches": after["switches"] - before["switches"],
        "threads": after["threads"], "rss_kib": statistics.median(m["rss_kib"] for m in memory),
        "anon_kib": statistics.median(m["anon_kib"] for m in memory),
        "owned_kib": statistics.median(m["anon_kib"] + m["swap_kib"] for m in memory),
        "cpu_us_per_sample": per_sample("cpu_us"), "stall_us_per_sample": per_sample("stall_us"),
        "cgroup_kib": statistics.median(m["cgroup_kib"] for m in memory),
        "wire_bytes": after["lo"]["bytes"] - before["lo"]["bytes"],
        "wire_packets": after["lo"]["packets"] - before["lo"]["packets"],
        "count": count, "sql": difference(before["sql"], after["sql"]),
        "sql_bytes": difference(before["sql_bytes"], after["sql_bytes"]), "rest": difference(before["rest"], after["rest"]),
        "pg_open": after["count"].get("pg_open"),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bot", action="append", required=True, metavar="NAME=PATH")
    parser.add_argument("--pods", type=int, default=1, help="bots per build")
    parser.add_argument("--warmup", type=float, default=120)
    parser.add_argument("--window", type=float, default=600)
    parser.add_argument("--first-cpu", type=int, default=(os.cpu_count() or 1) - 1)
    parser.add_argument("--cpus", help="CPU limit per bot; the production container has 0.0625")
    parser.add_argument("--env", action="append", default=[], metavar="KEY=VALUE")
    parser.add_argument("--fixture-env", action="append", default=[], metavar="KEY=VALUE")
    parser.add_argument("--logs", type=Path, help="save each bot's log here")
    parser.add_argument("--no-events", action="append", default=[], metavar="NAME", help="skip the first-event checks for this build")
    parser.add_argument("--timing-lock", type=Path, help="hold this file's lock while timing events")
    parser.add_argument("--out", type=Path)
    args = parser.parse_args()
    builds = {name: Path(path).resolve() for name, path in (item.split("=", 1) for item in args.bot)}
    extra = {"env": dict(item.split("=", 1) for item in args.env),
             "fixture": [part for item in args.fixture_env for part in ("-e", item)],
             "limit": ["--cpus", args.cpus] if args.cpus else []}
    prefix = "idle3466-" + secrets.token_hex(3)
    result = {"builds": {name: {"bytes": path.stat().st_size, "sha256": hashlib.sha256(path.read_bytes()).hexdigest()}
                         for name, path in builds.items()},
              "warmup": args.warmup, "window": args.window, "cpus": args.cpus, "env": extra["env"]}

    def save():
        text = json.dumps(result, indent=1, sort_keys=True)
        args.out.write_text(text + "\n") if args.out else print(text)

    with tempfile.TemporaryDirectory(prefix="idle3466-", ignore_cleanup_errors=True) as directory, contextlib.ExitStack() as cleanup:
        work = Path(directory)
        work.chmod(0o755)
        database = Database(cleanup, work, prefix, next(iter(builds.values())))
        pods, cpu = [], args.first_cpu
        for index in range(args.pods):
            order = list(builds.items())
            for build, binary in order if index % 2 == 0 else reversed(order):
                pods.append(Pod(cleanup, work, prefix, database, build, binary, index, cpu, extra))
                cpu -= 1
        print(f"{len(pods)} bots ready, warming up {args.warmup:.0f} s", file=sys.stderr, flush=True)
        time.sleep(args.warmup)
        with ThreadPoolExecutor(len(pods)) as pool:
            load = [os.getloadavg()]
            before = list(pool.map(Pod.snapshot, pods))
            memory = [[] for _ in pods]
            end = time.monotonic() + args.window
            while (left := end - time.monotonic()) > 0:
                time.sleep(min(left, 30))
                for samples, sample in zip(memory, pool.map(Pod.sample, pods)):
                    samples.append(sample)
            after = list(pool.map(Pod.snapshot, pods))
            load.append(os.getloadavg())
        result |= {"load_average": load, "rows": [window_row(*parts) for parts in zip(pods, before, after, memory)]}
        if args.out:
            save()  # A failed event check must not lose the window.
        if args.timing_lock:
            lock = cleanup.enter_context(args.timing_lock.open("a"))
            fcntl.flock(lock, fcntl.LOCK_EX)
        for pod, row in zip(pods, result["rows"]):
            if pod.build not in args.no_events:
                row["first_command_ms"] = pod.ask(do="command", name="help")["ms"]
                row["next_command_ms"] = []
                for _ in range(5):
                    time.sleep(1)
                    row["next_command_ms"].append(pod.ask(do="command", name="help")["ms"])
                row["first_voice_join_ms"] = pod.ask(do="voice_join")["ms"]
                answer = pod.ask(do="get", path="/readyz")
                row["ready_after"] = answer["status"]
                row["login"] = json.loads(answer["body"])["database_access"]["verdict"]
                jobs = json.loads(answer["body"]).get("jobs", {})
                row["failing_jobs"] = sorted(name for name, job in jobs.items() if job["consecutive_failures"])
            if args.logs:
                args.logs.mkdir(parents=True, exist_ok=True)
                (args.logs / f"{pod.build}-{pod.index}.log").write_text(pod.logs())
    save()


if __name__ == "__main__":
    main()
