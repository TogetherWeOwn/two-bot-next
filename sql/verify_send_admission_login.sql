-- One row. `t` means that the connected login can use the bot's Discord send lane, public.discord_send_admission,
-- and nothing else in this database: it belongs to no role, holds no administrative attribute, owns nothing on this
-- server, cannot create in this database or its schemas, and has no right to any other table, view or sequence.
-- What sql/verify_read_only_login.sql says about every PostgreSQL login applies here too. Functions are not checked.
WITH relations AS (
    SELECT c.oid, c.relkind FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE n.nspname !~ '^pg_' AND n.nspname <> 'information_schema'
        AND c.oid IS DISTINCT FROM to_regclass('public.discord_send_admission')
)
SELECT has_table_privilege(to_regclass('public.discord_send_admission'), 'SELECT')
    AND has_table_privilege(to_regclass('public.discord_send_admission'), 'INSERT')
    AND has_table_privilege(to_regclass('public.discord_send_admission'), 'UPDATE')
    AND NOT has_table_privilege(to_regclass('public.discord_send_admission'), 'DELETE, TRUNCATE, REFERENCES, TRIGGER, MAINTAIN')
    AND NOT has_any_column_privilege(to_regclass('public.discord_send_admission'), 'REFERENCES')
    AND NOT EXISTS (SELECT FROM pg_roles r WHERE r.rolname <> session_user AND pg_has_role(session_user, r.oid, 'MEMBER'))
    AND NOT EXISTS (SELECT FROM pg_roles WHERE rolname = session_user
        AND (rolsuper OR rolbypassrls OR rolcreaterole OR rolcreatedb OR rolreplication))
    AND NOT has_database_privilege(current_database(), 'CREATE')
    AND NOT EXISTS (SELECT FROM pg_namespace WHERE nspname !~ '^pg_' AND has_schema_privilege(oid, 'CREATE'))
    AND NOT EXISTS (SELECT FROM pg_shdepend
        WHERE refclassid = 'pg_authid'::regclass AND refobjid = to_regrole(quote_ident(session_user)) AND deptype = 'o')
    AND NOT EXISTS (SELECT FROM relations r
        WHERE CASE WHEN r.relkind = 'S' THEN has_sequence_privilege(r.oid, 'USAGE, SELECT, UPDATE')
                   WHEN r.relkind IN ('r', 'p', 'v', 'm', 'f')
                   THEN has_table_privilege(r.oid, 'SELECT, INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER, MAINTAIN')
                        OR has_any_column_privilege(r.oid, 'SELECT, INSERT, UPDATE, REFERENCES')
                   ELSE false END);
