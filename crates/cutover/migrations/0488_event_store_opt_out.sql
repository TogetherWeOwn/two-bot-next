-- rollback-compatible: The new trigger-only function revokes its own public EXECUTE and no prior grant.
-- The opt-out transaction holds SHARE ROW EXCLUSIVE on event_store before
-- it counts/deletes captures and inserts suppression. An earlier writer
-- commits before that lock is granted. A later writer waits on its implicit
-- ROW EXCLUSIVE lock, then this VOLATILE function reads the committed
-- suppression row with a fresh snapshot under READ COMMITTED.
CREATE OR REPLACE FUNCTION event_store_check_opt_out() RETURNS trigger
LANGUAGE plpgsql VOLATILE SET search_path = pg_catalog, pg_temp AS $$
BEGIN
    IF NEW.event_type = 'GUILD_AUDIT_LOG_ENTRY_CREATE'
        OR (NEW.user_id IS NULL AND NEW.actor_id IS NULL
            AND NEW.target_id IS NULL AND NEW.inviter_id IS NULL) THEN
        RETURN NEW;
    END IF;

    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'attributed event-store writes require read committed'
            USING ERRCODE = '0A000';
    END IF;

    IF EXISTS (
        SELECT 1 FROM public.privacy_opt_outs
        WHERE guild_id = NEW.guild_id
          AND member_id IN (NEW.user_id, NEW.actor_id, NEW.target_id, NEW.inviter_id)
    ) THEN
        RETURN NULL;
    END IF;
    RETURN NEW;
END;
$$;

REVOKE ALL ON FUNCTION event_store_check_opt_out() FROM PUBLIC;

CREATE TRIGGER trg_event_store_check_opt_out
BEFORE INSERT OR UPDATE ON event_store
FOR EACH ROW EXECUTE FUNCTION event_store_check_opt_out();
