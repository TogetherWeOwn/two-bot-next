-- One row. `t` means that this transaction is read-only, and that the connected login belongs to
-- two_bot_migrator_ro and to no other role. Neither of the two holds an administrative attribute,
-- owns anything on this server, can create in this database or its schemas, can write to its tables,
-- views or sequences, or can read the retention alert tables.
-- Run it with PGOPTIONS='-c default_transaction_read_only=on', as the workflow does.
-- `t` does not mean that the login can never write. PostgreSQL lets every login create large objects and
-- change its own settings and password, and create temporary tables in a database that allows everyone.
-- Functions are not checked either.
WITH who AS (
    SELECT * FROM pg_roles WHERE rolname IN (session_user, 'two_bot_migrator_ro')
),
relations AS (
    SELECT c.oid, c.relkind FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE n.nspname !~ '^pg_' AND n.nspname <> 'information_schema'
)
SELECT current_setting('transaction_read_only')::boolean
    AND pg_has_role(session_user, 'two_bot_migrator_ro', 'MEMBER')
    AND session_user <> 'two_bot_migrator_ro'
    AND NOT EXISTS (SELECT FROM pg_roles r WHERE r.rolname NOT IN (session_user, 'two_bot_migrator_ro')
        AND EXISTS (SELECT FROM who WHERE pg_has_role(who.oid, r.oid, 'MEMBER')))
    AND NOT EXISTS (SELECT FROM who
        WHERE rolsuper OR rolbypassrls OR rolcreaterole OR rolcreatedb OR rolreplication
           OR has_database_privilege(who.oid, current_database(), 'CREATE'))
    AND NOT EXISTS (SELECT FROM who, pg_namespace n
        WHERE n.nspname !~ '^pg_' AND has_schema_privilege(who.oid, n.oid, 'CREATE'))
    AND NOT EXISTS (SELECT FROM who JOIN pg_shdepend d
        ON d.refclassid = 'pg_authid'::regclass AND d.refobjid = who.oid AND d.deptype = 'o')
    AND NOT EXISTS (SELECT FROM who, relations r
        WHERE CASE WHEN r.relkind = 'S' THEN has_sequence_privilege(who.oid, r.oid, 'USAGE, UPDATE')
                   WHEN r.relkind IN ('r', 'p', 'v', 'm', 'f')
                   THEN has_table_privilege(who.oid, r.oid, 'INSERT, UPDATE, DELETE, TRUNCATE')
                        OR has_any_column_privilege(who.oid, r.oid, 'INSERT, UPDATE')
                   ELSE false END)
    AND NOT EXISTS (SELECT FROM who, relations r
        WHERE r.oid IN (to_regclass('public.retention_alerts'), to_regclass('public.retention_purge_checks'))
          AND has_any_column_privilege(who.oid, r.oid, 'SELECT'));
