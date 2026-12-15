-- Give the service groups their role-matrix access to member_level_role_choices
-- in the same deploy that creates it. The migration runner applies 0509 as
-- two_bot_migrator, which leaves the table with no runtime grant until the next
-- role plan, and the deploy job starts the new image right after migrations.
-- Without access the serving bot cannot read choices, and scheduled retention,
-- which locks every member-erasure table, fails even with no deletion pending.
-- Grants exactly the matrix's ordinary-table privileges, then refuses to finish
-- if a group still lacks one (a non-owner GRANT only warns), so the deploy stops
-- before rollout. Groups that do not exist yet get theirs from the role plan.
DO $choice_grants$
DECLARE
    privilege TEXT;
BEGIN
    IF EXISTS (SELECT FROM pg_roles WHERE rolname = 'two_bot_runtime') THEN
        GRANT SELECT, INSERT, UPDATE, DELETE ON member_level_role_choices TO two_bot_runtime;
        FOREACH privilege IN ARRAY ARRAY['SELECT', 'INSERT', 'UPDATE', 'DELETE'] LOOP
            IF NOT has_table_privilege('two_bot_runtime', 'member_level_role_choices', privilege) THEN
                RAISE EXCEPTION 'two_bot_runtime lacks % on member_level_role_choices', privilege;
            END IF;
        END LOOP;
    END IF;
    IF EXISTS (SELECT FROM pg_roles WHERE rolname = 'two_bot_migrator_ro') THEN
        GRANT SELECT ON member_level_role_choices TO two_bot_migrator_ro;
        IF NOT has_table_privilege('two_bot_migrator_ro', 'member_level_role_choices', 'SELECT') THEN
            RAISE EXCEPTION 'two_bot_migrator_ro lacks SELECT on member_level_role_choices';
        END IF;
    END IF;
END
$choice_grants$;
