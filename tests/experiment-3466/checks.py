"""Check what the bot reports, with real bot programs and a real PostgreSQL role.

    python3 checks.py --bot NAME=PATH [--bot NAME=PATH ...] --out checks.json

login    Takes access away from the bot's login and gives it back. After each step it
         reads /readyz and asks scripts/runtime_database_access.py for the verdict that
         an operator would get.
metrics  Reads /metrics through Cloudflare's runtime (run `npm ci` in wrangler/ first),
         with and without asking for gzip, and compares the pages.
"""

import argparse
import contextlib
import json
import os
import re
import secrets
import sys
import tempfile
import time
from pathlib import Path

import measure

sys.path.insert(0, str(measure.ROOT / "scripts"))
import runtime_database_access as operator

WORKERD = measure.ROOT / "wrangler/node_modules/workerd/bin/workerd"
CONFIG = """using Workerd = import "/workerd/workerd.capnp";
const config :Workerd.Config = (
  services = [(name = "main", worker = .reader), (name = "bot", external = (address = "127.0.0.1:8080", http = ()))],
  sockets = [(name = "http", address = "127.0.0.1:8787", http = (), service = "main")]);
const reader :Workerd.Worker = (
  modules = [(name = "reader.js", esModule = embed "reader.js")],
  compatibilityDate = "2026-09-29", bindings = [(name = "BOT", service = "bot")]);
"""
READER = """export default { async fetch(request, env) {
  const pages = [];
  for (const headers of [{}, { "accept-encoding": "gzip" }]) {
    const reply = await env.BOT.fetch("http://c/metrics", { headers });
    pages.push({ encoding: reply.headers.get("content-encoding"), text: await reply.text() });
  }
  return Response.json(pages);
} };
"""
STEPS = (
    ("access granted", None, "pass"),
    ("one privilege revoked", "REVOKE DELETE ON member_levels FROM two_bot_runtime", "fail"),
    ("privilege granted again", "GRANT DELETE ON member_levels TO two_bot_runtime", "pass"),
    ("login refused", "ALTER ROLE fixture_bot NOLOGIN", "unavailable"),
    ("login allowed again", "ALTER ROLE fixture_bot LOGIN", "pass"),
)


def login(database, pod):
    target = operator.target_of("127.0.0.1", 5432, pod.database)
    for step, change, expected in STEPS:
        if change:
            database.psql(change, pod.database)
        answer = pod.ask(do="get", path="/readyz")
        report = json.loads(answer["body"])
        code, message = operator.judge(answer["body"], report["build_revision"], target)
        verdict = report["database_access"]["verdict"]
        yield {"build": pod.build, "check": "login", "step": step, "readyz_status": answer["status"], "verdict": verdict,
               "operator_exit": code, "operator_message": message, "correct": verdict == expected and answer["status"] == 200}


def metrics(cleanup, pod, name):
    (pod.work / "config.capnp").write_text(CONFIG)
    (pod.work / "reader.js").write_text(READER)
    measure.container(cleanup, name, measure.RUNTIME, "serve", "/work/config.capnp", options=[
        "--network", f"container:{pod.fixture}", "--workdir", "/work", "--entrypoint", "/workerd", "--user", f"{os.getuid()}:{os.getgid()}",
        "-v", f"{WORKERD.resolve()}:/workerd:ro", "-v", f"{pod.work}:/work:ro"])
    read = "import urllib.request; print(urllib.request.urlopen('http://127.0.0.1:8787/').read().decode())"
    for _ in range(50):
        with contextlib.suppress(RuntimeError):
            pages = json.loads(measure.run("docker", "exec", pod.fixture, "python3", "-I", "-c", read))
            break
        time.sleep(0.2)
    else:
        raise RuntimeError("workerd never answered: " + measure.run("docker", "logs", name))
    plain, packed = (re.findall(r"^# TYPE \S+ \S+$", page["text"], re.M) for page in pages)
    return {"build": pod.build, "check": "metrics", "encodings": [page["encoding"] for page in pages],
            "families": len(packed), "characters": [len(page["text"]) for page in pages], "correct": plain == packed and len(packed) > 0}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bot", action="append", required=True, metavar="NAME=PATH")
    parser.add_argument("--out", type=Path)
    args = parser.parse_args()
    rows = []
    for name, path in (item.split("=", 1) for item in args.bot):
        prefix = "idle3466-" + secrets.token_hex(3)
        with tempfile.TemporaryDirectory(prefix="idle3466-", ignore_cleanup_errors=True) as directory, contextlib.ExitStack() as cleanup:
            work = Path(directory)
            work.chmod(0o755)
            binary = Path(path).resolve()
            database = measure.Database(cleanup, work, prefix, binary)
            pod = measure.Pod(cleanup, work, prefix, database, name, binary, 0, (os.cpu_count() or 1) - 1,
                              {"env": {}, "fixture": [], "limit": []})
            rows += login(database, pod)
            rows.append(metrics(cleanup, pod, prefix + "-workerd"))
    text = "[\n" + ",\n".join(json.dumps(row) for row in rows) + "\n]\n"
    print(text, end="")
    if args.out:
        args.out.write_text(text)


if __name__ == "__main__":
    main()
