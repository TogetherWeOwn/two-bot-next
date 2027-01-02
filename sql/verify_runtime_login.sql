-- Read-only check of the connected login against the runtime row of the matrix:
-- the identity a group-only verify cannot see. One row per finding; findings
-- name objects and privileges only, never the login or the database.
WITH
expected_objects AS (
-- @matrix
),
runtime AS (SELECT oid FROM pg_roles WHERE rolname = 'two_bot_runtime'),
migrator AS (SELECT oid FROM pg_roles WHERE rolname = 'two_bot_migrator'),
login AS (SELECT * FROM pg_roles WHERE rolname = current_user),
-- Catalog lookups and OID privilege calls need no schema access, so a login
-- without it gets findings instead of an error.
objects AS (
    SELECT e.schema_name, e.name, e.kind, c.oid AS rel
    FROM expected_objects e
    LEFT JOIN pg_namespace n ON n.nspname = e.schema_name
    LEFT JOIN pg_class c ON c.relnamespace = n.oid AND c.relname = e.name AND c.relkind IN ('r', 'p')
    WHERE e.kind IN ('table', 'runtime_only', 'admission', 'retained_aggregate')
),
-- Same runtime rights as verify_database_roles.sql grants the group.
required AS (
    SELECT o.*, p.name AS privilege FROM objects o
    CROSS JOIN (VALUES ('SELECT'), ('INSERT'), ('UPDATE'), ('DELETE')) p(name)
    WHERE o.kind IN ('table', 'runtime_only')
       OR (o.kind = 'admission' AND p.name <> 'DELETE')
       OR (o.kind = 'retained_aggregate' AND p.name <> 'UPDATE')
)
SELECT 'runtime group missing' WHERE NOT EXISTS (SELECT FROM runtime)
UNION ALL
SELECT 'login is not a runtime group member' FROM runtime
WHERE NOT pg_has_role(current_user, runtime.oid, 'MEMBER')
UNION ALL
SELECT 'login does not inherit the runtime group' FROM runtime
WHERE pg_has_role(current_user, runtime.oid, 'MEMBER') AND NOT pg_has_role(current_user, runtime.oid, 'USAGE')
UNION ALL
SELECT 'login is a migrator group member' FROM migrator
WHERE pg_has_role(current_user, migrator.oid, 'MEMBER')
UNION ALL
SELECT 'login has attribute ' || attribute FROM login,
    LATERAL (VALUES (rolsuper, 'SUPERUSER'), (rolbypassrls, 'BYPASSRLS'), (rolcreaterole, 'CREATEROLE'),
                    (rolcreatedb, 'CREATEDB'), (rolreplication, 'REPLICATION')) a(held, attribute)
WHERE held
UNION ALL
SELECT DISTINCT 'login owns ' || o.schema_name || '.' || o.name FROM objects o
JOIN pg_class c ON c.oid = o.rel
WHERE pg_has_role(current_user, c.relowner, 'USAGE')
UNION ALL
SELECT DISTINCT 'missing privilege: schema ' || o.schema_name || '/USAGE' FROM objects o
WHERE NOT EXISTS (SELECT FROM pg_namespace n
                  WHERE n.nspname = o.schema_name AND has_schema_privilege(current_user, n.oid, 'USAGE'))
UNION ALL
SELECT DISTINCT 'missing relation: ' || schema_name || '.' || name FROM required WHERE rel IS NULL
UNION ALL
SELECT 'missing privilege: ' || schema_name || '.' || name || '/' || privilege FROM required
WHERE rel IS NOT NULL AND NOT has_table_privilege(current_user, rel, privilege)
ORDER BY 1
