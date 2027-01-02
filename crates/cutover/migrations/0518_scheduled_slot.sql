-- A claim overwrites next_run_at with its lease, and a retry with its delay. Keep the time the
-- running occurrence was scheduled for, so a late run cannot move every later post (#3543).
-- Nullable and unused by older releases. A row without it takes next_run_at at its next claim.
ALTER TABLE scheduled_messages ADD COLUMN IF NOT EXISTS slot_at TEXT;

-- Every supported release writes updated_at on replacement, even when the
-- timestamp is unchanged. Claims, retries and completions leave it alone.
CREATE OR REPLACE FUNCTION scheduled_reset_slot() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
BEGIN
    NEW.slot_at := NULL;
    RETURN NEW;
END;
$$;

REVOKE ALL ON FUNCTION scheduled_reset_slot() FROM PUBLIC;

CREATE OR REPLACE TRIGGER trg_scheduled_reset_slot
BEFORE UPDATE OF updated_at ON scheduled_messages
FOR EACH ROW EXECUTE FUNCTION scheduled_reset_slot();
