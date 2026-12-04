#!/usr/bin/env python3
"""Create and delete a disposable row database from the protected workflow."""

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


def control(action, database, env):
    if psql(env, "SELECT current_database(), current_user") != f"{CONTROL_DB}|{CONTROL_ROLE}":
        raise ValueError("unexpected control database or role")
    run = os.environ["GITHUB_RUN_ID"]
    if not run.isdecimal():
        raise ValueError("invalid workflow run ID")
    marker = f"two-bot-row:{run}:{int(time.time())}"
    metadata = psql(env, "SELECT pg_get_userbyid(datdba), coalesce(shobj_description(oid, 'pg_database'), '')"
                         f" FROM pg_database WHERE datname = '{database}'")
    owner, _, existing_marker = metadata.partition("|")
    prior = re.fullmatch(r"two-bot-row:([0-9]+):([0-9]+)", existing_marker)
    if action == "drop" and (not prior or prior[1] != run):
        return
    if action == "sweep" and (not prior or time.time() - int(prior[2]) < 21600):
        return
    if owner and (owner != CONTROL_ROLE or not prior or action == "create"):
        raise ValueError("refusing to replace an unowned database or a lane with reset disabled")
    if owner:
        psql(env, f'DROP DATABASE "{database}" WITH (FORCE)')
    if action in {"drop", "sweep"}:
        if psql(env, f"SELECT count(*) FROM pg_database WHERE datname = '{database}'") != "0":
            raise ValueError("lane database survived cleanup")
        print(f"Verified removal of {database}")
        return

    # Keep connections closed until the PUBLIC grant has been revoked.
    psql(env, f'CREATE DATABASE "{database}" TEMPLATE template0 ALLOW_CONNECTIONS false',
         f"COMMENT ON DATABASE \"{database}\" IS '{marker}'",
         f'REVOKE ALL ON DATABASE "{database}" FROM PUBLIC',
         f'GRANT CONNECT, CREATE, TEMP ON DATABASE "{database}" TO "{database}"',
         f'ALTER DATABASE "{database}" ALLOW_CONNECTIONS true')
    psql({**env, "PGDATABASE": database}, f'GRANT USAGE, CREATE ON SCHEMA public TO "{database}"')
    oid = psql(env, f"SELECT oid FROM pg_database WHERE datname = '{database}'")
    if not oid.isdecimal():
        raise ValueError("lane database identity is missing")
    print(f"Prepared {database} with PostgreSQL OID {oid}")


def main():
    action, lane = sys.argv[1:]
    if action not in {"create", "reset", "drop", "sweep", "verify"} or lane not in LANES:
        raise ValueError("invalid row lane or database command")
    database = f"ts-two-bot-next-{lane}-db"
    target, role = (database, database) if action == "verify" else (CONTROL_DB, CONTROL_ROLE)
    env = connection(os.environ["ROW_DB_URL"], os.environ["ROW_DB_HOST"],
                     os.environ["ROW_DB_BRANCH"], target, role)
    if action == "verify":
        if psql(env, "SELECT current_database(), current_user") != f"{database}|{database}":
            raise ValueError("unexpected lane database or role")
        run = os.environ["GITHUB_RUN_ID"]
        marker = psql(env, "SELECT shobj_description(oid, 'pg_database') FROM pg_database"
                           " WHERE datname = current_database() AND pg_get_userbyid(datdba) = 'two_bot_row_control'")
        if not run.isdecimal() or not re.fullmatch(rf"two-bot-row:{run}:[0-9]+", marker):
            raise ValueError("database is not owned by this workflow run")
        if psql(env, "SELECT NOT (rolsuper OR rolcreatedb OR rolcreaterole OR rolreplication OR rolbypassrls)"
                     " AND NOT EXISTS (SELECT FROM pg_auth_members WHERE member = r.oid)"
                     " AND NOT EXISTS (SELECT FROM pg_db_role_setting WHERE setrole = r.oid)"
                     " AND NOT EXISTS (SELECT FROM pg_database WHERE datallowconn"
                     " AND datname NOT IN (current_database(), 'template1')"
                     " AND has_database_privilege(datname, 'CONNECT'))"
                     " FROM pg_roles r WHERE rolname = current_user") != "t":
            raise ValueError("lane login has elevated permissions, memberships, or access to another database")
        return
    control(action, database, env)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, KeyError, subprocess.SubprocessError, OSError):
        sys.exit("Row-lane database operation refused or failed. Check binding, isolation, and database ownership.")
