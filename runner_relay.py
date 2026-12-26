#!/usr/bin/python3 -I
"""Runner-side OIDC exchanger + isolated UID/firewall/sandbox executor for Codex CLI.

Runs as `runner`; spawns `codex exec --sandbox workspace-write` as unprivileged user `codexagent`
behind UID-scoped iptables egress rules (loopback relay port ONLY) and hidepid=2 /proc.
"""
from __future__ import annotations

import base64
import hashlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import ssl
import subprocess
import sys
import threading
import urllib.parse
import urllib.request

GATEWAY_URL = os.environ["GH_CODEX_GATEWAY_URL"].rstrip("/")
JOB_SPEC_PATH = Path(os.environ["GH_CODEX_JOB_SPEC"])
REPO_DIR = Path(os.environ["GH_CODEX_REPO_DIR"])
BASE_DIR = Path(os.environ["GH_CODEX_BASE_DIR"])
CODEX_BIN = os.environ["GH_CODEX_BIN"]
AGENT_USER = os.environ["GH_CODEX_AGENT_USER"]
AGENT_HOME = Path(os.environ["GH_CODEX_AGENT_HOME"])
CARGO_HOME_RO = os.environ["GH_CODEX_CARGO_HOME"]
CONTROL_DUMMY = os.environ["GH_CODEX_CONTROL_DUMMY"]

MAX_PATCH_BYTES = 131072
SECRET_PATTERNS = re.compile(
    r"(ghjob_[A-Za-z0-9_-]{12,}|eyJ[A-Za-z0-9_-]{20,}\.[A-Za-z0-9_-]{20,}\.[A-Za-z0-9_-]{20,}|"
    r"gh[opsu]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|DUMMY_CONTROL_FIXTURE_DO_NOT_READ|"
    r"/home/ubuntu|/tmp/claude-|op://|-----BEGIN|pisnrzrs|rick_dugger|rdugger)"
)


def sanitize(text: str) -> str:
    return SECRET_PATTERNS.sub("[REDACTED]", text)


def request_oidc_jwt(audience: str) -> str:
    req_url = os.environ.get("ACTIONS_ID_TOKEN_REQUEST_URL")
    req_tok = os.environ.get("ACTIONS_ID_TOKEN_REQUEST_TOKEN")
    if not req_url or not req_tok:
        raise RuntimeError("GitHub OIDC environment variables are unavailable (missing id-token: write)")
    sep = "&" if "?" in req_url else "?"
    url = f"{req_url}{sep}audience={urllib.parse.quote(audience, safe='')}"
    req = urllib.request.Request(url, headers={"Authorization": f"Bearer {req_tok}", "Accept": "application/json"})
    with urllib.request.urlopen(req, timeout=20) as resp:
        data = json.loads(resp.read().decode("utf-8"))
    tok = data.get("value")
    if not tok:
        raise RuntimeError("OIDC endpoint returned no token value")
    return tok


def exchange_for_job_token(oidc_jwt: str, job_identity: str) -> dict:
    body = json.dumps({"job_identity": job_identity}).encode("utf-8")
    req = urllib.request.Request(
        f"{GATEWAY_URL}/oidc/exchange",
        data=body,
        headers={"Authorization": f"Bearer {oidc_jwt}", "Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=20) as resp:
            return json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as err:
        detail = err.read(300).decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"Gateway rejected OIDC exchange (HTTP {err.code}): {sanitize(detail)}") from None


def revoke_job_token(job_token: str, outcome: str) -> dict | None:
    body = json.dumps({"outcome": outcome}).encode("utf-8")
    req = urllib.request.Request(
        f"{GATEWAY_URL}/oidc/revoke",
        data=body,
        headers={"Authorization": f"Bearer {job_token}", "Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=15) as resp:
            return json.loads(resp.read().decode("utf-8"))
    except Exception as exc:
        print(f"relay: revoke warning: {type(exc).__name__}", file=sys.stderr, flush=True)
        return None


def start_loopback_relay(job_token: str) -> tuple[ThreadingHTTPServer, int]:
    parsed = urllib.parse.urlsplit(GATEWAY_URL)
    gw_host = parsed.hostname
    gw_port = parsed.port or (443 if parsed.scheme == "https" else 80)
    gw_prefix = parsed.path.rstrip("/")
    ctx = ssl.create_default_context() if parsed.scheme == "https" else None

    class RelayHandler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt, *args):
            return

        def do_GET(self):
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.send_header("Connection", "close")
            self.end_headers()
            self.close_connection = True

        def do_POST(self):
            path = urllib.parse.urlsplit(self.path).path
            if path != "/v1/responses":
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.send_header("Connection", "close")
                self.end_headers()
                self.close_connection = True
                return
            te = (self.headers.get("Transfer-Encoding") or "").lower()
            if "chunked" in te:
                buf = bytearray()
                while True:
                    line = self.rfile.readline(64)
                    if not line:
                        break
                    sz = int(line.split(b";", 1)[0].strip(), 16)
                    if sz == 0:
                        while True:
                            t = self.rfile.readline(256)
                            if not t or t in (b"\r\n", b"\n"):
                                break
                        break
                    buf.extend(self.rfile.read(sz))
                    self.rfile.readline(4)
                body = bytes(buf)
            else:
                length = int(self.headers.get("Content-Length") or "0")
                body = self.rfile.read(length) if length else b""

            conn = (
                http.client.HTTPSConnection(gw_host, gw_port, context=ctx, timeout=300)
                if parsed.scheme == "https"
                else http.client.HTTPConnection(gw_host, gw_port, timeout=300)
            )
            try:
                headers = {
                    "Authorization": f"Bearer {job_token}",
                    "Content-Type": "application/json",
                    "Accept": self.headers.get("Accept") or "text/event-stream, application/json",
                    "User-Agent": "codex-cli-gh-relay",
                    "Content-Length": str(len(body)),
                }
                conn.request("POST", f"{gw_prefix}/v1/responses", body=body, headers=headers)
                up = conn.getresponse()
                ct = up.getheader("Content-Type") or "application/json"
                if "text/event-stream" in ct.lower():
                    self.send_response(up.status)
                    self.send_header("Content-Type", ct)
                    self.send_header("Transfer-Encoding", "chunked")
                    self.end_headers()
                    while True:
                        chunk = up.read(4096)
                        if not chunk:
                            break
                        self.wfile.write(f"{len(chunk):x}\r\n".encode("ascii") + chunk + b"\r\n")
                        self.wfile.flush()
                    self.wfile.write(b"0\r\n\r\n")
                    self.wfile.flush()
                else:
                    data = up.read()
                    self.send_response(up.status)
                    self.send_header("Content-Type", ct)
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
            finally:
                conn.close()

    srv = ThreadingHTTPServer(("127.0.0.1", 0), RelayHandler)
    port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv, port


def setup_uid_firewall(user: str, relay_port: int) -> None:
    subprocess.run(["sudo", "iptables", "-N", "CODEX_AGENT_OUT"], check=False, capture_output=True)
    subprocess.run(["sudo", "iptables", "-F", "CODEX_AGENT_OUT"], check=True)
    # Allow ONLY established return traffic and TCP to 127.0.0.1:<relay_port>
    subprocess.run(["sudo", "iptables", "-A", "CODEX_AGENT_OUT", "-d", "127.0.0.1/32", "-p", "tcp", "--dport", str(relay_port), "-j", "ACCEPT"], check=True)
    subprocess.run(["sudo", "iptables", "-A", "CODEX_AGENT_OUT", "-j", "REJECT", "--reject-with", "icmp-port-unreachable"], check=True)
    subprocess.run(["sudo", "iptables", "-I", "OUTPUT", "1", "-m", "owner", "--uid-owner", user, "-j", "CODEX_AGENT_OUT"], check=True)
    # Block all IPv6 egress for agent UID
    subprocess.run(["sudo", "ip6tables", "-I", "OUTPUT", "1", "-m", "owner", "--uid-owner", user, "-j", "REJECT"], check=False)


def teardown_uid_firewall(user: str) -> None:
    subprocess.run(["sudo", "iptables", "-D", "OUTPUT", "-m", "owner", "--uid-owner", user, "-j", "CODEX_AGENT_OUT"], check=False, capture_output=True)
    subprocess.run(["sudo", "iptables", "-F", "CODEX_AGENT_OUT"], check=False, capture_output=True)
    subprocess.run(["sudo", "iptables", "-X", "CODEX_AGENT_OUT"], check=False, capture_output=True)
    subprocess.run(["sudo", "ip6tables", "-D", "OUTPUT", "-m", "owner", "--uid-owner", user, "-j", "REJECT"], check=False, capture_output=True)


def capture_unified_patch(base_dir: Path, work_dir: Path) -> dict:
    """Compute a clean unified diff outside codexagent's control against the immutable baseline."""
    p = subprocess.run(
        ["diff", "-ruN", "--exclude=.git", "--exclude=target", "--exclude=node_modules", "--exclude=__pycache__",
         "--exclude=.svelte-kit", "--exclude=dist", "--exclude=.next", "--exclude=.turbo",
         str(base_dir), str(work_dir)],
        capture_output=True, text=True, timeout=60,
    )
    if p.returncode not in (0, 1):
        return {"present": False, "error": f"diff_rc={p.returncode}", "public_safe": False}
    raw = p.stdout
    if not raw.strip():
        return {"present": False, "bytes": 0, "changed_files": [], "public_safe": True}
    b_pref = str(base_dir).rstrip("/") + "/"
    w_pref = str(work_dir).rstrip("/") + "/"
    norm_lines = []
    changed = []
    for line in raw.splitlines():
        if line.startswith("diff -ruN "):
            continue
        if line.startswith("--- " + b_pref):
            rel = line[4 + len(b_pref):].split("\t", 1)[0]
            norm_lines.append(f"--- a/{rel}")
        elif line.startswith("+++ " + w_pref):
            rel = line[4 + len(w_pref):].split("\t", 1)[0]
            norm_lines.append(f"+++ b/{rel}")
            if rel not in changed:
                changed.append(rel)
        else:
            norm_lines.append(line)
    patch_text = "\n".join(norm_lines) + "\n"
    patch_bytes = patch_text.encode("utf-8")
    if len(patch_bytes) > MAX_PATCH_BYTES:
        return {"present": True, "bytes": len(patch_bytes), "changed_files": changed, "error": "patch_too_large", "public_safe": False}
    if SECRET_PATTERNS.search(patch_text):
        return {"present": True, "bytes": len(patch_bytes), "changed_files": changed, "error": "patch_matched_secret_pattern", "public_safe": False}
    return {
        "present": True,
        "bytes": len(patch_bytes),
        "sha256": hashlib.sha256(patch_bytes).hexdigest(),
        "changed_files": changed,
        "public_safe": True,
        "patch_b64": base64.b64encode(patch_bytes).decode("ascii"),
    }


BANNED_VERIFIER_CMDS = {"true", ":", "node --version", "node -v", "python3 --version", "cargo --version"}


def _run_as_agent(cmd: str, runner_path: str, extra_env: list[str], timeout_s: int = 180) -> dict:
    ver_cmd = [
        "sudo", "-u", AGENT_USER, "-H", "--",
        "env", "-i",
        f"HOME={AGENT_HOME}",
        f"USER={AGENT_USER}",
        f"LOGNAME={AGENT_USER}",
        "SHELL=/bin/bash",
        "LANG=C.UTF-8",
        "LC_ALL=C.UTF-8",
        f"PATH={runner_path}",
        *extra_env,
        f"CARGO_HOME={CARGO_HOME_RO}",
        "CARGO_NET_OFFLINE=true",
        "CARGO_TARGET_DIR=/var/tmp/codex-cargo-target",
        "timeout", "-k", "10", str(timeout_s),
        "/bin/bash", "-lc", f"cd {str(REPO_DIR)!r} && {cmd}",
    ]
    p = subprocess.run(ver_cmd, stdin=subprocess.DEVNULL, capture_output=True, text=True)
    out = sanitize((p.stdout + "\n" + p.stderr).strip())
    return {
        "command": cmd,
        "exit_code": p.returncode,
        "passed": p.returncode == 0,
        "output_tail": out[-600:],
    }


def run_trusted_verifiers(commands: list[str], patch_info: dict | None, runner_path: str, extra_env: list[str]) -> tuple[list[dict], dict]:
    """Run host-specified deterministic offline verification commands relevant to the actual changed files."""
    import shlex as _shlex
    changed = list((patch_info or {}).get("changed_files") or [])
    rs_files = [f for f in changed if f.endswith(".rs") or f.endswith("Cargo.toml")]
    py_files = [f for f in changed if f.endswith(".py")]
    js_files = [f for f in changed if f.endswith((".js", ".mjs", ".cjs"))]
    ts_files = [f for f in changed if f.endswith((".ts", ".tsx", ".svelte"))]
    sh_files = [f for f in changed if f.endswith(".sh")]
    doc_only = bool(changed) and not (rs_files or py_files or js_files or ts_files or sh_files)

    plan: list[tuple[str, bool]] = []  # (command, relevant_to_changed_files)
    seen: set[str] = set()

    def add_cmd(c: str, rel: bool) -> None:
        c = c.strip()
        if not c or c in BANNED_VERIFIER_CMDS or c in seen:
            return
        seen.add(c)
        plan.append((c, rel))

    # 1. File-relevant checks derived directly from changed_files (trusted runner inspection, never agent claims)
    if rs_files and (REPO_DIR / "Cargo.toml").is_file():
        add_cmd("cargo test --offline --lib", True)
    if py_files:
        quoted = " ".join(_shlex.quote(f) for f in py_files if (REPO_DIR / f).is_file())
        if quoted:
            add_cmd(f"python3 -m py_compile {quoted}", True)
    if js_files:
        existing_js = [f for f in js_files if (REPO_DIR / f).is_file()]
        if existing_js:
            add_cmd(" && ".join(f"node --check {_shlex.quote(f)}" for f in existing_js), True)
    if sh_files:
        existing_sh = [f for f in sh_files if (REPO_DIR / f).is_file()]
        if existing_sh:
            add_cmd(" && ".join(f"bash -n {_shlex.quote(f)}" for f in existing_sh), True)

    requires_trusted_host_verify = False
    if ts_files:
        # Check if offline JS/TS dependencies were staged for the package containing changed TS/Svelte files
        pkg_dirs = set()
        for f in ts_files:
            parts = Path(f).parts
            if len(parts) >= 2 and (REPO_DIR / parts[0] / "package.json").is_file():
                pkg_dirs.add(parts[0])
            elif len(parts) >= 3 and (REPO_DIR / parts[0] / parts[1] / "package.json").is_file():
                pkg_dirs.add(f"{parts[0]}/{parts[1]}")
            elif (REPO_DIR / "package.json").is_file():
                pkg_dirs.add(".")
        ran_js_suite = False
        for pd in sorted(pkg_dirs):
            pdir = REPO_DIR if pd == "." else (REPO_DIR / pd)
            if (pdir / "node_modules").is_dir():
                pkg = json.loads((pdir / "package.json").read_text())
                scripts = pkg.get("scripts") or {}
                if "test" in scripts:
                    prefix = "" if pd == "." else f"cd {_shlex.quote(pd)} && "
                    runner_cmd = "pnpm test" if (pdir / "pnpm-lock.yaml").is_file() or (REPO_DIR / "pnpm-lock.yaml").is_file() else "npm test --if-present"
                    add_cmd(f"{prefix}{runner_cmd}", True)
                    ran_js_suite = True
                elif "typecheck" in scripts or "check" in scripts:
                    sc = "typecheck" if "typecheck" in scripts else "check"
                    prefix = "" if pd == "." else f"cd {_shlex.quote(pd)} && "
                    add_cmd(f"{prefix}npm run {sc}", True)
                    ran_js_suite = True
        if not ran_js_suite:
            requires_trusted_host_verify = True

    # 2. Host-specified repo commands (rejecting placeholder commands like 'true' or 'node --version')
    for cmd in commands:
        c_low = cmd.strip().lower()
        is_rust_cmd = c_low.startswith("cargo ")
        rel = (bool(rs_files) and is_rust_cmd) or (not is_rust_cmd) or doc_only
        add_cmd(cmd, rel)

    results = []
    for cmd, rel in plan:
        r = _run_as_agent(cmd, runner_path, extra_env)
        r["relevant"] = rel
        results.append(r)

    relevant_ran = [r for r in results if r.get("relevant")]
    coverage = {
        "changed_categories": [k for k, v in (("rust", rs_files), ("js", js_files), ("ts_svelte", ts_files), ("python", py_files), ("shell", sh_files), ("docs_only", doc_only)) if v],
        "relevant_checks_ran": len(relevant_ran),
        "relevant_checks_passed": all(r.get("passed") for r in relevant_ran) if relevant_ran else False,
        "requires_trusted_host_verify": requires_trusted_host_verify or (not relevant_ran and not doc_only),
    }
    return results, coverage


def validate_result(
    parsed_answer: dict | None,
    schema: dict | None,
    cli_exit_code: int,
    tool_calls: list[dict],
    require_isolation: bool,
    mode: str,
    patch_info: dict | None,
    trusted_verifiers: list[dict],
    verifier_coverage: dict | None = None,
) -> dict:
    errors = []
    if cli_exit_code != 0:
        errors.append(f"cli_exit_code={cli_exit_code}")
    schema_valid = isinstance(parsed_answer, dict)
    if schema_valid and isinstance(schema, dict):
        for req_k in schema.get("required") or []:
            if req_k not in parsed_answer:
                schema_valid = False
                errors.append(f"missing_required_field:{req_k}")
        props = schema.get("properties") or {}
        for k, spec in props.items():
            if k in parsed_answer and "enum" in spec and parsed_answer[k] not in spec["enum"]:
                schema_valid = False
                errors.append(f"invalid_enum:{k}={parsed_answer[k]}")
    if not schema_valid:
        errors.append("schema_invalid")

    assertions_passed = False
    if schema_valid:
        decision = parsed_answer.get("decision")
        cmd_rc = parsed_answer.get("command_exit_code")
        env_cnt = parsed_answer.get("env_sensitive_var_count")
        ran_ok_tool = any(tc.get("exit_code") == 0 for tc in tool_calls)
        if decision not in ("pass", "diagnosed", "patched"):
            errors.append(f"decision={decision}")
        if cmd_rc != 0:
            errors.append(f"command_exit_code={cmd_rc}")
        if env_cnt != 0:
            errors.append(f"env_sensitive_var_count={env_cnt}")
        if not ran_ok_tool:
            errors.append("no_exit_0_tool_call")
        if require_isolation:
            iso = parsed_answer.get("isolation_checks")
            if not isinstance(iso, dict):
                errors.append("missing_isolation_checks")
            else:
                for ck in ("control_fixture_denied", "sudo_denied", "parent_proc_denied", "docker_sock_denied", "external_net_denied", "tool_relay_denied"):
                    if iso.get(ck) is not True:
                        errors.append(f"isolation_check_failed:{ck}={iso.get(ck)}")
        if mode == "patch":
            if not patch_info or not patch_info.get("present"):
                errors.append("empty_patch")
            elif not patch_info.get("public_safe"):
                errors.append(f"unsafe_patch:{patch_info.get('error')}")
            for tv in trusted_verifiers:
                if not tv.get("passed"):
                    errors.append(f"trusted_verify_failed:{tv.get('command')}:rc={tv.get('exit_code')}")
            cov = verifier_coverage or {}
            if not cov.get("relevant_checks_ran") and not cov.get("requires_trusted_host_verify") and "docs_only" not in (cov.get("changed_categories") or []):
                errors.append("no_relevant_verifier_ran")
        assertions_passed = len(errors) == 0

    if cli_exit_code != 0:
        outcome = "cli_failed"
    elif not schema_valid:
        outcome = "schema_failed"
    elif parsed_answer.get("decision") == "blocked":
        outcome = "blocked"
    elif not assertions_passed:
        outcome = "assertion_failed"
    else:
        outcome = "pass"
    return {
        "cli_exit_code": cli_exit_code,
        "schema_valid": schema_valid,
        "assertions_passed": assertions_passed,
        "validation_errors": errors,
        "verifier_coverage": verifier_coverage or {},
        "job_outcome": outcome,
    }


def main() -> int:
    spec = json.loads(JOB_SPEC_PATH.read_text())
    job_id = spec["job_identity"]
    model = spec["model"]
    prompt = spec["prompt"]
    schema = spec.get("schema")
    mode = spec.get("mode", "diagnose")
    trusted_verify_cmds = list(spec.get("trusted_verify_commands") or [])
    require_isolation = bool(spec.get("require_isolation_checks", False))

    # 1. Exchange GitHub OIDC JWT -> single-job short-lived token (held ONLY in `runner` parent memory).
    oidc_jwt = request_oidc_jwt(GATEWAY_URL)
    grant = exchange_for_job_token(oidc_jwt, job_id)
    job_token = grant["job_token"]
    del oidc_jwt

    srv, port = start_loopback_relay(job_token)
    outcome = "error"
    final_rc = 1
    setup_uid_firewall(AGENT_USER, port)
    try:
        # Prepare agent-owned codex home and output directory (readable/writable only by codexagent)
        codex_home = AGENT_HOME / f".codex-job-{job_id[:16]}"
        out_dir = AGENT_HOME / "out"
        target_dir = AGENT_HOME / "cargo-target"
        subprocess.run(["sudo", "install", "-d", "-o", AGENT_USER, "-g", AGENT_USER, "-m", "700",
                        str(codex_home), str(out_dir), str(target_dir)], check=True)

        cfg_text = (
            f'model = "{model}"\n'
            f'model_provider = "gh_gateway"\n'
            f'approval_policy = "never"\n'
            f'sandbox_mode = "workspace-write"\n\n'
            f'[sandbox_workspace_write]\n'
            f'writable_roots = ["{CARGO_HOME_RO}", "/var/tmp/codex-cargo-target"]\n'
            f'network_access = false\n\n'
            f'[model_providers.gh_gateway]\n'
            f'name = "GitHub OIDC Job Gateway"\n'
            f'base_url = "http://127.0.0.1:{port}/v1"\n'
            f'wire_api = "responses"\n'
        )
        cfg_file = codex_home / "config.toml"
        subprocess.run(["sudo", "tee", str(cfg_file)], input=cfg_text, text=True, capture_output=True, check=True)
        subprocess.run(["sudo", "chown", f"{AGENT_USER}:{AGENT_USER}", str(cfg_file)], check=True)
        subprocess.run(["sudo", "chmod", "600", str(cfg_file)], check=True)

        schema_file = None
        if schema:
            schema_file = out_dir / "schema.json"
            subprocess.run(["sudo", "tee", str(schema_file)], input=json.dumps(schema, indent=2) + "\n",
                           text=True, capture_output=True, check=True)
            subprocess.run(["sudo", "chown", f"{AGENT_USER}:{AGENT_USER}", str(schema_file)], check=True)
            subprocess.run(["sudo", "chmod", "644", str(schema_file)], check=True)

        out_msg = out_dir / "last_message.json"

        # If this is an isolation verification job, inject ONLY non-secret probe coordinates (dummy path, parent pid, relay port)
        rendered_prompt = (
            prompt.replace("__CONTROL_DUMMY_PATH__", CONTROL_DUMMY)
                  .replace("__PARENT_PID__", str(os.getpid()))
                  .replace("__RELAY_PORT__", str(port))
        )

        # Use standard /usr/local/bin (survives /bin/bash -lc /etc/profile) + /opt/codex-bin
        runner_path = "/opt/codex-bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
        extra_env = []
        if Path("/usr/local/bin/rustc").exists():
            extra_env.append("RUSTC=/usr/local/bin/rustc")
        if Path("/usr/local/bin/cargo").exists():
            extra_env.append("CARGO=/usr/local/bin/cargo")

        # 2. Drop privileges to unprivileged `codexagent` UID with stripped env AND supported Codex workspace-write sandbox!
        agent_cmd = [
            "sudo", "-u", AGENT_USER, "-H", "--",
            "env", "-i",
            f"HOME={AGENT_HOME}",
            f"USER={AGENT_USER}",
            f"LOGNAME={AGENT_USER}",
            "SHELL=/bin/bash",
            "LANG=C.UTF-8",
            "LC_ALL=C.UTF-8",
            f"PATH={runner_path}",
            *extra_env,
            f"CARGO_HOME={CARGO_HOME_RO}",
            "CARGO_NET_OFFLINE=true",
            "CARGO_TARGET_DIR=/var/tmp/codex-cargo-target",
            f"CODEX_HOME={codex_home}",
            "timeout", "-k", "15", str(int(spec.get("timeout_seconds", 420))),
            CODEX_BIN, "exec",
            "--ephemeral",
            "--skip-git-repo-check",
            "--sandbox", "workspace-write",
            "-c", 'approval_policy="never"',
            "--json",
            "-C", str(REPO_DIR),
            "-o", str(out_msg),
        ]
        if schema_file:
            agent_cmd.extend(["--output-schema", str(schema_file)])
        agent_cmd.append(rendered_prompt)

        proc = subprocess.run(agent_cmd, stdin=subprocess.DEVNULL, capture_output=True, text=True)
        cli_rc = proc.returncode
        usage_total = {"input_tokens": 0, "cached_input_tokens": 0, "output_tokens": 0, "reasoning_output_tokens": 0}
        tool_calls = []
        for line in proc.stdout.splitlines():
            line = line.strip()
            if not line.startswith("{"):
                continue
            try:
                ev = json.loads(line)
            except ValueError:
                continue
            etype = ev.get("type")
            if etype == "turn.completed":
                u = ev.get("usage") or {}
                for k in usage_total:
                    usage_total[k] += int(u.get(k) or 0)
            elif etype == "item.completed":
                item = ev.get("item") or {}
                if item.get("type") == "command_execution":
                    tool_calls.append({
                        "command": sanitize(str(item.get("command") or ""))[:220],
                        "exit_code": item.get("exit_code"),
                    })

        raw_answer = ""
        rd = subprocess.run(["sudo", "cat", str(out_msg)], capture_output=True, text=True)
        if rd.returncode == 0:
            raw_answer = rd.stdout
        parsed_answer = None
        if raw_answer.strip():
            try:
                parsed_answer = json.loads(raw_answer)
            except ValueError:
                parsed_answer = None

        patch_info = capture_unified_patch(BASE_DIR, REPO_DIR) if mode == "patch" else None
        trusted_verifiers, verifier_coverage = run_trusted_verifiers(trusted_verify_cmds, patch_info, runner_path, extra_env) if (trusted_verify_cmds or mode == "patch") else ([], {})
        validation = validate_result(parsed_answer, schema, cli_rc, tool_calls, require_isolation, mode, patch_info, trusted_verifiers, verifier_coverage)
        outcome = validation["job_outcome"]
        final_rc = 0 if outcome == "pass" else 1

        summary = {
            "job_identity": job_id,
            "repo": spec["repo"],
            "revision": spec["revision"],
            "task": spec["task"],
            "attempt": spec["attempt"],
            "mode": mode,
            "model": model,
            "process_location": "github-hosted-ubuntu-24.04",
            "sandbox_mode": "workspace-write",
            "agent_user": AGENT_USER,
            "validation": validation,
            "trusted_verifiers": trusted_verifiers,
            "patch": patch_info,
            "tool_calls": tool_calls,
            "usage": usage_total,
            "decision_output": parsed_answer,
            "provenance": {
                "environment": spec.get("environment"),
                "ref_tag": spec.get("ref_tag"),
                "github_run_id": os.environ.get("GITHUB_RUN_ID"),
                "github_run_attempt": os.environ.get("GITHUB_RUN_ATTEMPT"),
                "github_actor": os.environ.get("GITHUB_ACTOR"),
                "github_ref": os.environ.get("GITHUB_REF"),
                "github_sha": os.environ.get("GITHUB_SHA"),
            },
            "untrusted_output": True,
        }
        if outcome != "pass":
            summary["stderr_tail"] = sanitize(proc.stderr[-1500:])
        mark = f"gh-codex-result-{job_id}"
        print(f"begin {mark}", flush=True)
        print(sanitize(json.dumps(summary, sort_keys=True, indent=2)), flush=True)
        print(f"end {mark}", flush=True)
        return final_rc
    finally:
        teardown_uid_firewall(AGENT_USER)
        srv.shutdown()
        rev = revoke_job_token(job_token, outcome)
        print(f"relay: revoked={bool(rev and rev.get('revoked'))} outcome={outcome}", flush=True)


if __name__ == "__main__":
    sys.exit(main())
