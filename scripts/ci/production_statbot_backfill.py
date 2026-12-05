"""Verify the bounds and database identities for a protected history page."""

import datetime as dt
import os
import re
import subprocess
import time

from production_schema_gate import pins_from_url, verify_binding
from schema_gate_common import Refused, require
from script_intake import decode_json

GUILD = "326474832151838730"
SNOWFLAKE = r"[1-9][0-9]{15,19}"
PRODUCTION_ORIGIN = "https://two-bot-next-production.5150.workers.dev"


def bounded(value, maximum):
    require(re.fullmatch(r"[1-9][0-9]{0,2}", value) and int(value) <= maximum, "invalid cap")
    return value


def bind_copy(env, live, mode):
    reference = env.get("BACKUP", "")
    require(re.fullmatch(r"[a-zA-Z0-9_-]{1,100}", reference) and reference == env["STATBOT_BACKUP_REF"],
            "backup reference mismatch")
    if mode == "apply":
        backup_at = dt.datetime.fromisoformat(env["STATBOT_BACKUP_AT"])
        now = dt.datetime.now(dt.timezone.utc)
        require(backup_at.tzinfo is not None and backup_at.utcoffset() == dt.timedelta(0)
                and dt.timedelta(0) <= now - backup_at <= dt.timedelta(hours=2),
                "provider backup is stale")
    host, db, branch = pins_from_url(env["STATBOT_COPY_DATABASE_URL"])
    require(host.endswith(".psdb.cloud") and db == live[1] and branch == env["STATBOT_COPY_BRANCH"]
            and branch.lower() != live[2].lower(), "restore must use the pinned separate provider branch")


def invocation(env):
    mode, channel, cursor = (env[key] for key in ("MODE", "CHANNEL", "CURSOR"))
    require(mode in ("dry-run", "apply", "restore"), "unknown mode")
    before = env.get("BEFORE", "")
    if mode != "restore":
        require(re.fullmatch(SNOWFLAKE, before) and before == env["STATBOT_BACKFILL_BEFORE"],
                "history ceiling is not pinned")
    require(re.fullmatch(SNOWFLAKE, channel) and channel == env["STATBOT_BACKFILL_CHANNEL_ID"],
            "channel is not approved")
    require(cursor in ("resume", "start") or re.fullmatch(SNOWFLAKE, cursor), "invalid cursor")
    require(mode != "apply" or cursor != "resume", "apply must pin the stored checkpoint")
    rows = bounded(env["MAX_ROWS"], 100)
    seconds = bounded(env["MAX_SECONDS"], 120)
    live = verify_binding(env["TWO_DATABASE_URL"], *(env["TWO_BOT_PRODUCTION_" + key]
                                                    for key in ("HOST", "DATABASE", "BRANCH_ID")))
    require(live[0].endswith(".psdb.cloud") and live[2], "expected PlanetScale production identity")
    if mode != "dry-run":
        bind_copy(env, live, mode)
    receipt = env.get("RESTORE_RECEIPT", "")
    if mode == "restore":
        require(re.fullmatch(r"[0-9T:Z+.-]{20,35} [a-f0-9]{64} [0-9]{1,3} [0-9]{1,3}", receipt),
                "invalid receipt")
    else:
        require(not receipt, "unexpected restore receipt")
    command = ["target/debug/backfill-metadata", f"--protected-history={mode}", f"--guild={GUILD}",
               f"--channel={channel}", "--allow-live-guild", f"--max-rows={rows}", f"--expected-cursor={cursor}",
               f"--restore-receipt={receipt}", f"--before={before}"]
    return command, int(seconds)


# The stored history cursor is a message ID and a fixed state word, never member data.
CURSOR = r"(?:start \(unset\)|[1-9][0-9]{0,19} \((?:in progress|done)\))"
RECEIPT = re.compile(
    rf"(?:dry-run|apply): [0-9]{{1,3}} source rows, no history writes\. Stored cursor: {CURSOR}\.|"
    r"Scoped backfill restore verified\.|"
    rf"Scoped restore rehearsed\. Committed [0-9]{{1,3}} source rows\. New cursor: {CURSOR}\. Restore receipt: "
    r"[0-9T:Z+.-]{20,35} [a-f0-9]{64} [0-9]{1,3} [0-9]{1,3}"
)


def main():
    try:
        require(os.environ["GITHUB_RUN_ATTEMPT"] == "1", "protected dispatch rerun refused")
        start = time.monotonic()
        command, seconds = invocation(os.environ)
        if os.environ["MODE"] != "restore":
            require_capture(os.environ["PRODUCTION_WORKER_URL"], seconds)
        remaining = seconds - (time.monotonic() - start)
        require(remaining > 0, "execution budget exhausted")
        keys = ("PATH", "TWO_DATABASE_URL", "STATBOT_COPY_DATABASE_URL", "DISCORD_TOKEN", "GITHUB_STEP_SUMMARY",
                "DISCORD_STAFF_ALERT_CHANNEL_ID", "DISCORD_AUDIT_LOG_CHANNEL_ID",
                "DISCORD_MODERATION_LOG_CHANNEL_ID", "DISCORD_TICKET_CATEGORY_ID", "DISCORD_TICKET_PANEL_CHANNEL_ID")
        runtime = {k: os.environ[k] for k in keys if k in os.environ}
        runtime.update(TWO_ANALYTICS_BACKFILL_ENABLED="1", TWO_DB_POOL_MAX="2")
        result = subprocess.run(command, env=runtime, text=True, capture_output=True, timeout=remaining, check=True)
    except (Refused, KeyError, ValueError, OSError, subprocess.SubprocessError):
        raise SystemExit("Protected history step refused or timed out. Check the stored cursor before retrying.") from None
    summary = result.stdout.strip()
    if not RECEIPT.fullmatch(summary):
        raise SystemExit("Protected history step returned no recognized receipt. Check the stored cursor.")
    print(summary)


def require_capture(origin, seconds):
    require(origin == PRODUCTION_ORIGIN, "capture probe requires the production Worker origin")
    timeout = min(5, seconds)
    reply = subprocess.run(
        ["curl", "-q", "-fsS", "--proto", "=https", "--max-filesize", "65536",
         "--write-out", "\n%{http_code}", origin + "/readyz"],
        env={"PATH": os.defpath}, capture_output=True, timeout=timeout, check=True,
    )
    body, _, code = reply.stdout.rpartition(b"\n")
    require(code == b"200" and len(body) <= 65_536, "production readiness refused")
    try:
        report = decode_json(body)
    except (ValueError, RecursionError):
        raise Refused("production readiness refused") from None
    require(isinstance(report, dict) and report.get("statbot_capture_active") is True,
            "capture readiness is unavailable")


if __name__ == "__main__":
    main()
