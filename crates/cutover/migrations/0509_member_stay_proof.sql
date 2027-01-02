-- rollback-compatible: Earlier versions do not know the columns. A checkpoint they write does not match verified_checkpoint, which ends every proof.
-- TRUE only while joined_at is the time that Discord gave for the current stay
-- and the bot has missed no member event since. Never set again without a new join.
-- No backfill: what is already recorded proves neither.
ALTER TABLE members ADD COLUMN stay_proven boolean;

-- The checkpoint up to which the bot missed no member event, as session_id:seq.
ALTER TABLE gateway_sessions ADD COLUMN verified_checkpoint text;

CREATE FUNCTION members_unset_stay_proof() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
BEGIN
    NEW.stay_proven := NULL;
    RETURN NEW;
END;
$$;

REVOKE ALL ON FUNCTION members_unset_stay_proof() FROM PUBLIC;

-- Imports and earlier versions replace the time and leave the column as it is.
-- So every new time unsets it, and the writer with proof sets it afterwards, in
-- the same transaction.
CREATE TRIGGER trg_members_unset_stay_proof
BEFORE UPDATE OF joined_at ON members FOR EACH ROW
WHEN (OLD.stay_proven AND NEW.joined_at IS DISTINCT FROM OLD.joined_at)
EXECUTE FUNCTION members_unset_stay_proof();
