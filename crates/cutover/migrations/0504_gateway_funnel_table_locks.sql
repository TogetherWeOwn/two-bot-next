-- rollback-compatible: Only PUBLIC access to the new trigger function is revoked. The retained writer still acquires its own table locks.
-- Older writers take the table locks before issuing the checkpoint.
-- The current writer requests them here, before gateway_apply_funnel
-- takes the shard lock and reads the privacy and checkpoint state.
CREATE FUNCTION gateway_lock_funnel_tables() RETURNS trigger
LANGUAGE plpgsql VOLATILE SECURITY INVOKER SET search_path = pg_catalog, pg_temp AS $gateway$
BEGIN
    IF current_setting('two_bot.gateway_funnel_lock_mode', true) = 'inline'
       AND nullif(current_setting('two_bot.gateway_funnel_request', true), '') IS NOT NULL THEN
        PERFORM set_config('search_path', format('pg_catalog, %I, pg_temp', TG_TABLE_SCHEMA), true);
        LOCK TABLE events, invite_snapshots, members, privacy_opt_outs IN ROW EXCLUSIVE MODE;
        PERFORM set_config('two_bot.gateway_funnel_lock_mode', 'locked', true);
    END IF;
    RETURN NEW;
END;
$gateway$;

REVOKE ALL ON FUNCTION gateway_lock_funnel_tables() FROM PUBLIC;

-- PostgreSQL fires BEFORE INSERT triggers in name order.
CREATE TRIGGER gateway_00_lock_funnel_tables
BEFORE INSERT ON gateway_sessions FOR EACH ROW EXECUTE FUNCTION gateway_lock_funnel_tables();
