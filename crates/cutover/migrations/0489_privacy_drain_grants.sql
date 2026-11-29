-- Bootstrap can apply migrations before the scoped role exists. The role
-- plan reconciles both ACLs for that path and when Store is installed later.
DO $privacy_grants$
BEGIN
    IF EXISTS (SELECT FROM pg_roles WHERE rolname = 'two_bot_runtime') THEN
        EXECUTE format('GRANT DELETE ON TABLE %I.voice_create_reservations TO two_bot_runtime',
                       current_schema());
        IF to_regclass(format('%I.backfill_history_messages', current_schema())) IS NOT NULL THEN
            EXECUTE format('REVOKE INSERT, UPDATE ON TABLE %I.backfill_history_messages FROM two_bot_runtime',
                           current_schema());
        END IF;
    END IF;
END
$privacy_grants$;
