"""Verify the production identity index or grade the disposable capture replay."""

import argparse
import os
import subprocess
from pathlib import Path
from urllib.parse import unquote, urlsplit

from production_schema_gate import verify_binding
from schema_gate_common import Refused
from script_intake import decode_json

INDEX_SQL = """
SELECT EXISTS (
    SELECT FROM pg_catalog.pg_index i
    JOIN pg_catalog.pg_class c ON c.oid = i.indexrelid
    JOIN pg_catalog.pg_am am ON am.oid = c.relam
    WHERE i.indrelid = 'public.event_store'::regclass
      AND i.indexrelid = to_regclass('public.idx_event_store_member_ids')
      AND i.indisvalid AND i.indisready AND i.indislive
      AND i.indpred IS NULL AND am.amname = 'gin'
      AND i.indnatts = 1
      AND pg_get_expr(i.indexprs, i.indrelid) = 'ARRAY[actor_id, target_id, user_id, inviter_id]'
), EXISTS (SELECT FROM public.gateway_boot_directives
           WHERE guild_id = '326474832151838730' AND shard_id = 0 AND consumed_at IS NULL);
"""


def verify_index():
    url = os.environ["TWO_BOT_PRODUCTION_PLAN_DATABASE_URL"]
    host, db, _ = verify_binding(url, *(os.environ["TWO_BOT_PRODUCTION_" + key]
                                       for key in ("HOST", "DATABASE", "BRANCH_ID")))
    login = urlsplit(url)
    if not login.username or not login.password:
        raise ValueError("missing index-reader credentials")
    connection = {
        "PATH": os.environ["PATH"], "PGHOST": host, "PGPORT": "5432", "PGDATABASE": db,
        "PGUSER": unquote(login.username), "PGPASSWORD": unquote(login.password),
        "PGSSLROOTCERT": "/etc/ssl/certs/ca-certificates.crt", "PGSSLMODE": "verify-full",
        "PGCONNECT_TIMEOUT": "5", "PGOPTIONS": "-c statement_timeout=5000 -c default_transaction_read_only=on",
    }
    result = subprocess.run(["psql", "-XAtwq", "-v", "ON_ERROR_STOP=1"], input=INDEX_SQL,
                            env=connection, capture_output=True, text=True, timeout=15, check=True)
    if result.stdout not in ("t|t\n", "t|f\n"):
        raise ValueError("event-store member index missing, invalid, or mismatched")
    return result.stdout == "t|t\n"


def exchanges(report, enabled):
    flags = dict.fromkeys(("channel_activity", "voice_presence", "member_update", "member_lifecycle"), enabled)
    total = report["total"]
    trips = total["db_round_trips"]
    counts = [total[key] for key in ("sqlx_statements", "dispatch_commits", "capture_worker_commits")]
    if (report["backend"] != "pg" or report["capture"] != flags
            or any(type(value) is not bool for value in report["capture"].values())
            or report["disposable_databases_dropped"] is not True or total["events"] != 960
            or type(trips) is not int or any(type(n) is not int or n < 0 for n in counts)
            or trips <= 0 or trips != sum(counts) or total["db_round_trips_per_event"] != trips / 960):
        raise ValueError("incomplete replay evidence")
    return trips


def verify_budget(off, on):
    before, after = exchanges(off, False), exchanges(on, True)
    if after > 16 * 960 or after * 5 > before * 6:
        raise ValueError("capture replay exceeds 16 exchanges/event or 20% overhead")
    return f"Statbot SQL exchanges/event over 960 events: {before / 960:.4f} off, {after / 960:.4f} on."


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("index")
    budget = commands.add_parser("budget")
    budget.add_argument("reports", nargs=2, type=Path)
    args = parser.parse_args()
    try:
        if args.command == "index":
            print("identify_armed=" + ("true" if verify_index() else "false"))
        else:
            print(verify_budget(*(decode_json(path.read_bytes()) for path in args.reports)))
    except (Refused, ValueError, KeyError, TypeError, OSError, RecursionError, subprocess.SubprocessError):
        parser.exit(1, f"Statbot {args.command} gate refused. Check the index or capture replay budget.\n")


if __name__ == "__main__":
    main()
