#!/usr/bin/env python3
"""Start an image with no network and check start, readiness, music transport and shutdown.

    python3 run.py bot IMAGE
    python3 run.py music IMAGE

Every container shares one namespace that has only a loopback interface, so an
image cannot fetch anything later. The peer is fake_discord.py. The music check
counts encrypted packets. It does not decode or play audio.
Prints one JSON object. Exits nonzero on the first failed check. Removes only
the containers it started; the `exp3460-fake` helper image stays.
"""

import argparse
from contextlib import contextmanager
import json
from pathlib import Path
import subprocess
import tempfile
import time
import uuid

HERE = Path(__file__).resolve().parent
FAKE = "exp3460-fake"
POSTGRES = "postgres:18-alpine"
GUILD, CHANNEL, PLAYER = "222200000000000001", "333300000000000001", "444400000000000001"
CA = "/etc/cloudflare/certs/cloudflare-containers-ca.crt"
FRAMES, SILENCE = 55, 5


def docker(*args, check=True, timeout=60):
    result = subprocess.run(["docker", *args], capture_output=True, text=True, timeout=timeout)
    if check and result.returncode:
        raise SystemExit(f"FAIL docker {args[0]}: {result.stderr.strip()}")
    return result.stdout.strip()


def require(condition, message):
    if not condition:
        raise SystemExit(f"FAIL {message}")


def poll(probe, message, seconds=60):
    deadline = time.monotonic() + seconds
    while not (value := probe()):
        require(time.monotonic() < deadline, message() if callable(message) else message)
        time.sleep(0.05)
    return value


class Bench:
    def __init__(self, tls):
        self.tls, self.prefix, self.names = tls, f"exp3460-{uuid.uuid4().hex[:8]}", []

    def run(self, name, image, *command, env=(), options=()):
        name = f"{self.prefix}-{name}"
        self.names.append(name)
        settings = [part for key, value in dict(env).items() for part in ("--env", f"{key}={value}")]
        docker("run", "--detach", "--name", name, *options, *settings, image, *command)
        return name

    def image(self, name, image, *command, env=(), options=()):
        return self.run(name, image, *command, env=env, options=(
            "--network", f"container:{self.fake}", "--memory", "256m", *options))

    def start_fake(self):
        hosts = ("gateway.discord.gg", "voice-1.discord.media", "music.internal")
        self.fake = self.run("fake", FAKE, options=(
            "--network", "none", "--cap-add", "NET_ADMIN", "--tmpfs", "/out",
            "--volume", f"{self.tls}:/tls:ro", *(part for host in hosts for part in ("--add-host", f"{host}:127.0.0.1"))))
        poll(lambda: "fake discord ready" in docker("logs", self.fake), "the fake Discord did not start")
        interfaces = docker("exec", self.fake, "ls", "/sys/class/net").split()
        require(interfaces == ["lo"], f"the namespace must have only loopback, not {interfaces}")

    def get(self, url, timeout=30):
        code = ("import sys,urllib.request as u,urllib.error as e\n"
                "try: r=u.urlopen(sys.argv[1],timeout=float(sys.argv[2]))\n"
                "except e.HTTPError as x: r=x\n"
                "except OSError: sys.exit()\n"
                "print(r.status); print(r.read().decode())")
        out = docker("exec", self.fake, "python", "-c", code, url, str(timeout), timeout=timeout + 30)
        status, _, body = out.partition("\n")
        return (int(status), body) if status else None

    def seen(self):
        return json.loads(docker("exec", self.fake, "cat", "/out/fake.json"))

    def running(self, name):
        require(docker("inspect", "--format", "{{.State.Running}}", name) == "true",
                f"{name} exited early:\n{docker('logs', '--tail', '20', name)}")

    def stop(self, name, within=15):
        # `docker stop` would hide a hang by falling back to SIGKILL.
        written = [line for line in docker("diff", name).splitlines()
                   if not (line.split(" ", 1)[1] + "/").startswith("/etc/") or line.endswith(".pem")]
        require(not written, f"{name} wrote to its filesystem: {written}")
        started = time.monotonic()
        docker("kill", "--signal", "TERM", name)
        code = docker("wait", name, timeout=within)
        require(code == "0", f"{name} exited {code} after SIGTERM:\n{docker('logs', '--tail', '20', name)}")
        return round(time.monotonic() - started, 2)


@contextmanager
def bench():
    with tempfile.TemporaryDirectory(prefix="exp3460-") as scratch:
        tls = Path(scratch)
        (tls / "san").write_text("subjectAltName=DNS:gateway.discord.gg,DNS:*.discord.media,DNS:music.internal\n")
        for command in (
            "req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 -subj /CN=fake-ca -keyout ca.key -out ca.pem",
            "req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=fake -keyout server.key -out server.csr",
            "x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 2 -extfile san -out server.crt",
        ):
            subprocess.run(["openssl", *command.split()], cwd=tls, check=True, capture_output=True)
        (tls / "server.pem").write_text((tls / "server.key").read_text() + (tls / "server.crt").read_text())
        tls.chmod(0o755)
        (tls / "ca.pem").chmod(0o644)
        running = Bench(tls)
        try:
            running.start_fake()
            yield running
        finally:
            for name in running.names:
                docker("rm", "--force", "--volumes", name, check=False)


def bot(image):
    with bench() as at:
        database = "ts-two-bot-next-s1-db"
        postgres = at.run("postgres", POSTGRES, env={"POSTGRES_HOST_AUTH_METHOD": "trust", "POSTGRES_DB": database},
                          options=("--network", f"container:{at.fake}", "--tmpfs", "/var/lib/postgresql"))
        poll(lambda: "ready" in docker("logs", postgres) and "accepting" in docker(
            "exec", postgres, "pg_isready", "-h", "127.0.0.1", check=False), "Postgres did not start")
        store = {"DATABASE_URL": f"postgres://postgres@127.0.0.1/{database}", "TWO_DATABASE_TLS": "local-only"}

        rows = at.image("migrate", image, "--row-staging", env=store)
        poll(lambda: at.running(rows) or at.get("http://127.0.0.1:8080/health"), "row staging did not start", 120)
        at.stop(rows)

        started = time.monotonic()
        name = at.image("bot", image, env=store | {
            "DISCORD_TOKEN": "fake-bot", "GUILD_ID": GUILD, "DISCORD_GATEWAY_URL": "ws://127.0.0.1:9001",
            "DISCORD_API_BASE": "http://127.0.0.1:9002"})
        health = poll(lambda: at.running(name) or at.get("http://127.0.0.1:8080/health"), "/health did not answer")
        require(health == (200, '{"status":"ok"}'), f"/health answered {health}")

        last = {}

        def ready():
            at.running(name)
            status, body = at.get("http://127.0.0.1:8080/readyz")
            last.update(json.loads(body))
            return status == 200

        poll(ready, lambda: f"/readyz did not reach 200: {last}\n{docker('logs', '--tail', '60', name)}", 25)
        elapsed = round(time.monotonic() - started, 2)
        require(all(state == "ready" for _, state in last["components"]), f"/readyz said {last['components']}")
        require(at.seen()["identified"] == ["bot"], "the bot did not identify once")
        return {"readyz": 200, "components": dict(last["components"]), "start_to_ready_s": elapsed,
                "sigterm_to_exit_s": at.stop(name)}


def music(image):
    with bench() as at:
        room = {"MUSIC_GUILD_ID": GUILD, "MUSIC_CHANNEL_ID": CHANNEL}

        def worker(name, env):
            return at.image(name, image, env=room | env, options=("--volume", f"{at.tls}/ca.pem:{CA}:ro"))

        trust = {"SSL_CERT_FILE": CA}
        listener = worker("listener", trust | {"MUSIC_ROLE": "listen", "MUSIC_DISCORD_TOKEN": "fake-listener",
                                               "MUSIC_LISTEN_SECONDS": "90", "MUSIC_LISTEN_FOR": PLAYER})
        poll(lambda: at.running(listener) or "music listener ready" in docker("logs", listener),
             "the listener did not join")
        player = worker("player", trust | {"MUSIC_QUALIFICATION": "1", "MUSIC_EPOCH": "7",
                                           "MUSIC_DISCORD_TOKEN": "fake-player"})
        status, body = poll(lambda: at.running(player) or at.get("http://127.0.0.1:8080/receipt", 60),
                            "the player did not listen")
        receipt = json.loads(body)
        require(status == 200 and receipt["failure"] is None, f"/receipt answered {status} {body}")
        require(receipt["opus_frames_sent"] == FRAMES, f"sent {receipt['opus_frames_sent']} frames, not {FRAMES}")
        poll(lambda: at.seen()["relayed"] == FRAMES + SILENCE, lambda: f"the voice server relayed {at.seen()['relayed']}", 10)
        listened = at.stop(listener)
        heard = json.loads(docker("logs", listener).splitlines()[-1])["listener"]
        seen = at.seen()
        total = FRAMES + SILENCE
        require(heard["ok"] and heard["joins_heard"] == 1, f"the listener reported {heard}")
        require(heard["media_datagrams"] == seen["relayed"] == total, f"the listener heard {heard['media_datagrams']}")
        require((seen["rtp_frames"], seen["dave_marked"], seen["rtp_rejected"], seen["rtp_gaps"]) == (total, total, 0, 0),
                f"the voice server saw {seen}")
        require(seen["dave_group"], "no DAVE group formed")
        docker("rm", "--force", player)

        session = worker("session", {"MUSIC_EPOCH": "7", "MUSIC_DISCORD_TOKEN": "fake-player",
                                     "MUSIC_HEARTBEAT_KEY": "0" * 32, "NNTUNE_API_KEY": "ntk_fake",
                                     "NNTUNE_API_BASE": "https://api.nntune.com",
                                     "NNTUNE_STREAM_ORIGIN": "https://stream.nntune.com"})
        answer = poll(lambda: at.running(session) or at.get("http://127.0.0.1:8080/control"), "the session did not listen")
        require(answer[0] == 405, f"GET /control answered {answer[0]}, not 405")
        poll(lambda: at.seen()["rest"].get("POST /heartbeat"), "the session sent no heartbeat")
        return {"receipt": 200, "opus_frames_sent": FRAMES, "voice_server_frames": seen["rtp_frames"],
                "listener_datagrams": heard["media_datagrams"], "dave_group": True,
                "opus_payload_bytes": sum(seen["sizes"]), "rtp_bytes": seen["rtp_bytes"],
                "median_gap_ms": seen["median_gap_ms"], "listener_sigterm_to_exit_s": listened,
                "session_sigterm_to_exit_s": at.stop(session)}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("check", choices=("bot", "music"))
    parser.add_argument("image")
    args = parser.parse_args()
    docker("build", "--quiet", "--file", str(HERE / "fake.Dockerfile"), "--tag", FAKE, str(HERE), timeout=300)
    result = {"bot": bot, "music": music}[args.check](args.image)
    print(json.dumps({"check": args.check, "image": args.image, **result}, indent=2))


if __name__ == "__main__":
    main()
