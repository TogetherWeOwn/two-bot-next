#!/usr/bin/env python3
"""Run the bot for many simulated Discord servers inside one small box. See README.md.

    run.py search --run direct=BOT --start 100 --out NEW_DIR
    run.py repeat --run direct=BOT@200 --run lean=OTHER_BOT@1000 --repeat 3 --out NEW_DIR

The box is one container with no outside network that holds the bots and their Postgres. Discord is
played from a second container on the same loopback, so its cost is not charged to the box.
"""
import argparse
import datetime
import fcntl
import hashlib
import json
import os
import pathlib
import subprocess
import threading
import time

HERE = pathlib.Path(__file__).resolve().parent
IMAGE = "experiment-3457-box"
CPUS, MEMORY = 4, "8g"
# Messages each server gets first, then seconds of traffic before and during the measured part.
# A bot stops growing after about 1,800 messages, which is 5 hours of the fixed traffic.
FILL, SETTLE, MEASURE = (int(os.environ.get(name, default)) for name, default in [("FILL", 1800), ("SETTLE", 60), ("MEASURE", 120)])
# Discord drops a command that is not answered in 3 seconds. 150 ms is the target in docs/metrics.md.
P95_LIMIT_MS = 150
LOCK = "/tmp/experiment-timing.lock"
# How the bots are run.
SETUPS = {
    # Today: every bot connects to Postgres itself.
    "direct": {"pooler": False, "env": {}},
    # Every bot connects through one PgBouncer that also runs in the box.
    "pooled": {"pooler": True, "env": {}},
    # Pooled, and each bot gets one memory arena and one worker thread.
    "lean": {"pooler": True, "env": {"MALLOC_ARENA_MAX": "1", "TOKIO_WORKER_THREADS": "1"}},
    # Lean, and one bot starts every half second. Each bot's 15-minute cleanup blocks every server's
    # writes, so bots that start together queue behind each other's cleanups.
    "spaced": {"pooler": True, "env": {"MALLOC_ARENA_MAX": "1", "TOKIO_WORKER_THREADS": "1", "START_EVERY_MS": "500"}},
}


def sh(*args, check=True):
    done = subprocess.run([str(arg) for arg in args], capture_output=True, text=True)
    if check and done.returncode:
        raise RuntimeError(f"{' '.join(map(str, args))}: {done.stderr.strip() or done.stdout.strip()}")
    return done.stdout.strip()


def now():
    return datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds")


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def private_folder(out):
    """Create `out`. It must be new, and no other user may be able to swap a folder above it."""
    parent = out.parent.resolve(strict=True)
    for folder in (parent, *parent.parents):
        info = folder.stat()
        others_can_write = info.st_mode & 0o022 and not info.st_mode & 0o1000  # sticky, like /tmp
        if info.st_uid not in (0, os.getuid()) or others_can_write:
            raise PermissionError(f"other users can change {folder}. Use a folder from mktemp -d")
    out = parent / out.name
    out.mkdir(mode=0o700)
    return out


def other_boxes(name):
    """Boxes on this machine besides `name`. Runs that overlap share its load, so they are not independent."""
    names = sh("docker", "ps", "--filter", "name=experiment-3457-", "--format", "{{.Names}}").split()
    return {other for other in names if other != name and not other.endswith("-discord")}


def cgroup(container_id):
    return pathlib.Path(f"/sys/fs/cgroup/system.slice/docker-{container_id}.scope")


def stat(folder, file, key):
    try:
        lines = (folder / file).read_text().splitlines()
    except FileNotFoundError:
        raise RuntimeError("a container stopped") from None
    for line in lines:
        if line.split()[0] == key:
            return int(line.split()[1])
    return 0


class Box:
    def __init__(self, name, work):
        self.name, self.work = name, work
        self.remove()
        try:
            self.start()
            self.wait_for_postgres()
        except BaseException:
            self.remove()
            raise

    def start(self):
        self.id = sh(
            "docker", "run", "-d", "--name", self.name, "--network", "none", "--cpus", CPUS, "--memory", MEMORY,
            "--memory-swap", MEMORY, "--shm-size", "1g", "--ulimit", "nofile=1048576", "--pids-limit", "-1",
            "--cap-add", "SYS_PTRACE",  # lets memory() read Postgres's own pages
            "-v", f"{self.work}:/work",
            "-e", "POSTGRES_USER=bot", "-e", "POSTGRES_PASSWORD=bot", "-e", "POSTGRES_DB=two", IMAGE,
            "-c", "listen_addresses=127.0.0.1", "-c", "max_connections=8000", "-c", "shared_buffers=512MB",
            "-c", "max_wal_size=256MB", "-c", "fsync=off",  # the shared disk's speed is not part of the result
        )
        self.cgroup = cgroup(self.id)
        self.image = sh("docker", "inspect", "-f", "{{.Image}}", self.id)

    def wait_for_postgres(self):
        for _ in range(120):
            if subprocess.run(["docker", "exec", self.name, "psql", "-h", "127.0.0.1", "-U", "bot", "two", "-c", "select 1"],
                              capture_output=True, env={**os.environ, "PGPASSWORD": "bot"}).returncode == 0:
                return
            time.sleep(1)
        raise RuntimeError("Postgres did not start")

    def exec(self, *args):
        return sh("docker", "exec", self.name, *args)

    def query(self, sql):
        return self.exec("psql", "-U", "bot", "two", "-XAtc", sql)

    def held(self):
        """MiB the kernel cannot take back. When this reaches the limit, it kills a process."""
        return sum(stat(self.cgroup, "memory.stat", part) for part in ("anon", "shmem", "kernel")) // 2**20

    def held_or_fail(self):
        if stat(self.cgroup, "memory.events", "oom_kill"):
            raise RuntimeError("ran out of memory")
        return self.held()

    def usage(self):
        discord = cgroup(sh("docker", "inspect", "-f", "{{.Id}}", f"{self.name}-discord"))
        return {
            "at": time.monotonic(),
            "cores_used": stat(self.cgroup, "cpu.stat", "usage_usec"),
            "cores_waited": stat(self.cgroup, "cpu.stat", "throttled_usec"),
            "fake_discord_cores_used": stat(discord, "cpu.stat", "usage_usec"),
        }

    def memory(self):
        """Proportional memory of the bots and the database, so shared pages count once."""
        script = (
            "for p in /proc/[0-9]*; do read c < $p/comm; "
            "while read k v _; do [ \"$k\" = Pss: ] && echo $c $v; done < $p/smaps_rollup; done 2>/dev/null; true"
        )
        total = {}
        for line in self.exec("bash", "-c", script).splitlines():
            name, kib = line.rsplit(" ", 1)
            name = {"two-bot": "bots", "postgres": "postgres", "pgbouncer": "pgbouncer"}.get(name, "other")
            total[name] = total.get(name, 0) + int(kib) / 1024
        return {f"{name}_mib": round(mib, 1) for name, mib in sorted(total.items())}

    def remove(self):
        sh("docker", "rm", "-f", "-v", f"{self.name}-discord", self.name, check=False)


def follow(process, seen):
    for line in process.stdout:
        seen.append(line.strip())


def wait_for(seen, text, process, limit, each_minute=lambda: None):
    end = time.monotonic() + limit
    minute = 0
    while not any(line.startswith(text) for line in seen):
        if process.poll() is not None:
            raise RuntimeError(f"stopped before '{text}': {process.stderr.read()[-800:]}")
        if time.monotonic() > end:
            raise RuntimeError(f"no '{text}' after {limit} s")
        if time.monotonic() >= minute:
            each_minute()
            minute = time.monotonic() + 60
        time.sleep(0.1)


def point(bot, label, servers, out, group, lock=True):
    """One box, one server count. Returns the result with its verdict."""
    work = out / "work"
    sh("rm", "-rf", work)
    (work / "logs").mkdir(parents=True)
    sh("cp", bot, work / "two-bot")
    sh("cp", os.environ.get("RIG", HERE / "target/release/rig"), work / "rig")
    result = {"setup": label, "servers": servers, "group": group, "started_at": now(),
              "bot_sha256": sha256(work / "two-bot"), "rig_sha256": sha256(work / "rig")}
    box = Box(f"experiment-3457-{os.getpid()}", work)
    setup = SETUPS[label]
    result |= {"box": box.name, "image": box.image, "load_average_before": os.getloadavg()[0]}
    said, booted, beside = [], [], set()
    try:
        sh("docker", "exec", "-e", "TWO_DATABASE_TLS=local-only", box.name, "/work/rig", "migrate")
        box.query("ALTER ROLE bot SET statement_timeout = '15s'")
        port = 5432
        if setup["pooler"]:
            port = 6432
            sh("docker", "exec", "-d", box.name, "bash", "-c",
               "exec gosu postgres pgbouncer /etc/pgbouncer/experiment.ini 2> /work/pgbouncer.log")
        discord = subprocess.Popen(
            ["docker", "run", "--rm", "--name", f"{box.name}-discord", "--network", f"container:{box.name}", "--cpus", "4",
             "--memory", "4g", "--ulimit", "nofile=1048576", "-v", f"{work}:/work", "--entrypoint", "/work/rig", IMAGE,
             "load", "--servers", str(servers), "--fill", str(FILL), "--settle", str(SETTLE), "--measure", str(MEASURE), "--out", "/work/result.json"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        threading.Thread(target=follow, args=(discord, said), daemon=True).start()
        wait_for(said, "listening", discord, 60)
        extra = [arg for name, value in setup["env"].items() for arg in ("-e", f"{name}={value}")]
        fleet = subprocess.Popen(
            ["docker", "exec", *extra, box.name, "/work/rig", "fleet", "--servers", str(servers), "--bot", "/work/two-bot",
             "--logs", "/work/logs", "--database", f"postgres://bot:bot@127.0.0.1:{port}/two"], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        threading.Thread(target=follow, args=(fleet, booted), daemon=True).start()
        started = time.monotonic()
        wait_for(booted, "ready", fleet, 1800)
        result["boot_seconds"] = round(time.monotonic() - started, 1)
        result["filled_messages_each"] = FILL
        started = time.monotonic()
        wait_for(said, "filled", discord, 3600, box.held_or_fail)
        result["fill_seconds"] = round(time.monotonic() - started, 1)
        held = result["held_mib_each_minute"] = []
        with open(LOCK, "a") as turn:
            if lock:
                fcntl.flock(turn, fcntl.LOCK_EX)
            beside |= other_boxes(box.name)
            (work / "go").touch()
            wait_for(said, "measuring", discord, 120 + SETTLE)
            result["measured_from"] = now()
            before = box.usage()
            wait_for(said, "measured", discord, 60 + MEASURE, lambda: held.append(box.held_or_fail()))
            after = box.usage()
            result["measured_until"] = now()
        seconds = after.pop("at") - before.pop("at")
        result |= {name: round((after[name] - before[name]) / 1e6 / seconds, 3) for name in after}
        result["memory"] = box.memory()
        result["database_connections"] = int(box.query(
            "select count(*) from pg_stat_activity where backend_type = 'client backend' and application_name <> 'psql'"))
        result["out_of_memory_kills"] = stat(box.cgroup, "memory.events", "oom_kill")
        wait_for(said, "done", discord, 120)
        result |= json.loads((work / "result.json").read_text())
        result["errors"]["bots_stopped"] = sum(line.startswith("stopped") for line in booted)
        result["passed"], result["why"] = verdict(result)
    except RuntimeError as error:
        killed = sh("docker", "inspect", "-f", "{{.State.OOMKilled}}", box.name)
        result |= {"passed": False, "why": [f"{str(error)[:400]} (killed for lack of memory: {killed})"]}
    finally:
        with open(work / "postgres.log", "w") as log:
            subprocess.run(["docker", "logs", box.name], stdout=log, stderr=log)
        box.remove()
    if not result["passed"]:
        kept = out / f"failed-{label}-{servers}-{int(time.time())}"
        kept.mkdir()
        logs = [work / "logs" / f"bot-{line.split()[1]}.log" for line in booted if line.startswith("stopped")]
        sh("cp", work / "postgres.log", *logs, kept)
    result["load_average_after"] = os.getloadavg()[0]
    result["other_boxes"] = sorted(beside | other_boxes(box.name))
    result["ended_at"] = now()
    return result


def verdict(result):
    why = [f"{name}: {count}" for name, count in result["errors"].items() if count]
    rows = result["rows"]
    if rows["rows_for_wrong_server"]:
        why.append(f"rows for the wrong server: {rows['rows_for_wrong_server']}")
    if rows["messages_saved"] != rows["messages_sent"]:
        why.append(f"saved {rows['messages_saved']} of {rows['messages_sent']} messages")
    if rows["messages_missing"]:
        why.append(f"messages not saved where they were sent: {rows['messages_missing']}")
    if not rows["members_expected"] == rows["members_with_xp"] == rows["members_with_first_message"]:
        why.append(f"{rows['members_expected']} members posted, {rows['members_with_xp']} have XP, "
                   f"{rows['members_with_first_message']} have a first message")
    if result["out_of_memory_kills"]:
        why.append(f"out of memory kills: {result['out_of_memory_kills']}")
    first = result["command_first_response"]
    if first["count"] == 0 or first["p95_ms"] > P95_LIMIT_MS:
        why.append(f"slow: p95 first response {first['p95_ms']} ms")
    if first["over_3s"]:
        why.append(f"slow: {first['over_3s']} commands answered after 3 s")
    if result["command_finished"]["over_3s"]:
        why.append(f"slow: {result['command_finished']['over_3s']} commands finished after 3 s")
    if result["event_saved"]["over_3s"]:
        why.append(f"slow: {result['event_saved']['over_3s']} events saved after 3 s")
    return not why, why


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("command", choices=["search", "repeat"])
    parser.add_argument("--run", action="append", required=True, metavar="SETUP=BOT[@SERVERS]",
                        help=f"setup ({', '.join(SETUPS)}) and release build of two-bot; give once per version")
    parser.add_argument("--start", type=int, default=100)
    parser.add_argument("--repeat", type=int, default=1)
    parser.add_argument("--out", type=pathlib.Path, required=True, help="folder to create; an existing one is refused")
    parser.add_argument("--group", default=f"{now()}-{os.getpid()}", help="name to store with runs you start together")
    parser.add_argument("--no-lock", action="store_true", help="skip the lock that keeps timed runs apart on a shared host")
    args = parser.parse_args()
    try:
        args.out = private_folder(args.out)
    except OSError as error:
        parser.error(f"--out: {error}")
    runs = []
    for run in args.run:
        label, bot = run.split("=", 1)
        bot, _, servers = bot.partition("@")
        runs.append((label, bot, int(servers or 0)))

    def measure(label, bot, servers):
        result = {"bot": pathlib.Path(bot).name} | point(bot, label, servers, args.out, args.group, not args.no_lock)
        with open(args.out / "results.jsonl", "a") as file:
            file.write(json.dumps(result) + "\n")
        print(f"{label} {servers}: {'pass' if result['passed'] else 'fail ' + '; '.join(result['why'])}", flush=True)
        return result

    def sustains(label, bot, servers):
        """A busy host can slow one run down, so a run that was only too slow gets a second try."""
        result = measure(label, bot, servers)
        too_slow = not result["passed"] and all(reason.startswith("slow: ") for reason in result["why"])
        return (measure(label, bot, servers) if too_slow else result)["passed"]

    if args.command == "search":
        for label, bot, _ in runs:
            good, bad = 0, None
            while bad is None or bad - good > max(5, good // 20):
                servers = (good + bad) // 2 if bad else good * 2 or args.start
                if sustains(label, bot, servers):
                    good = servers
                else:
                    bad = servers
            print(f"{label}: highest pass {good}, lowest fail {bad}", flush=True)
        return
    for _ in range(args.repeat):
        for run in runs:
            measure(*run)


if __name__ == "__main__":
    main()
