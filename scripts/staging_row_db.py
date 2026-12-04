#!/usr/bin/env python3
"""Delete expired disposable row databases from the protected workflow."""

import os
import re
import subprocess
import sys
import time
from urllib.parse import unquote, urlsplit


LANES = {"s1", "s2", "s3"}
CONTROL_DB = "two_bot_row_control"
CONTROL_ROLE = "two_bot_row_control"


def connection(raw, host, branch, database, role):
    url = urlsplit(raw)
    scope_matches = (
        re.fullmatch(r"[a-z0-9-]+\.pg\.psdb\.cloud", host)
        and re.fullmatch(r"[a-z0-9]+", branch)
        and url.scheme in {"postgres", "postgresql"}
        and url.hostname == host
        and url.port in {None, 5432}
        and url.path == f"/{database}"
        and url.username == f"{role}.{branch}"
        and bool(url.password)
        and url.query == "sslmode=verify-full"
        and not url.fragment
    )
    if not scope_matches:
        raise ValueError("database binding does not match the row target")
    return {
        "PATH": os.environ["PATH"],
        "PGHOST": host,
        "PGPORT": "5432",
        "PGDATABASE": database,
        "PGUSER": url.username,
        "PGPASSWORD": unquote(url.password),
        "PGSSLMODE": "verify-full",
        "PGSSLROOTCERT": "/etc/ssl/certs/ca-certificates.crt",
        "PGCONNECT_TIMEOUT": "10",
        "PGOPTIONS": "-c statement_timeout=60000 -c search_path=pg_catalog",
    }


def psql(env, *statements):
    cmd = ["psql", "-XAt", "-v", "ON_ERROR_STOP=1"]
    for sql in statements:
        cmd.extend(["-c", sql])
    result = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=90)
    if result.returncode:
        raise ValueError("PostgreSQL row-lane command failed")
    return result.stdout.strip()


def sweep(database, env):
    if psql(env, "SELECT current_database(), current_user") != f"{CONTROL_DB}|{CONTROL_ROLE}":
        raise ValueError("unexpected control database or role")
    metadata = psql(env, "SELECT pg_get_userbyid(datdba), coalesce(shobj_description(oid, 'pg_database'), '')"
                         f" FROM pg_database WHERE datname = '{database}'")
    owner, _, marker = metadata.partition("|")
    run = re.fullmatch(r"two-bot-row:[0-9]+:([0-9]+)", marker)
    if not run or time.time() - int(run[1]) < 21600:
        return
    if owner != CONTROL_ROLE:
        raise ValueError("refusing to delete a database owned by another role")
    psql(env, f'DROP DATABASE "{database}" WITH (FORCE)')
    if psql(env, f"SELECT count(*) FROM pg_database WHERE datname = '{database}'") != "0":
        raise ValueError("lane database survived cleanup")
    print(f"Verified removal of {database}")


def main():
    [lane] = sys.argv[1:]
    if lane not in LANES:
        raise ValueError("invalid row lane")
    env = connection(os.environ["ROW_DB_URL"], os.environ["ROW_DB_HOST"],
                     os.environ["ROW_DB_BRANCH"], CONTROL_DB, CONTROL_ROLE)
    sweep(f"ts-two-bot-next-{lane}-db", env)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, KeyError, subprocess.SubprocessError, OSError):
        sys.exit("Row-lane database operation refused or failed. Check binding, isolation, and database ownership.")
