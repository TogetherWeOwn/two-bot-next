-- rollback-compatible: The new trigger-only function revokes its own public EXECUTE. Prior code has no history writer.
CREATE OR REPLACE FUNCTION refuse_runtime_history_write() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
BEGIN
    IF NOT pg_has_role((SELECT relowner FROM pg_class WHERE oid = TG_RELID), 'USAGE') THEN
        RAISE EXCEPTION 'author-attributed history storage is retired' USING ERRCODE = '42501';
    END IF;
    RETURN NULL;
END;
$$;

REVOKE ALL ON FUNCTION refuse_runtime_history_write() FROM PUBLIC;

CREATE TRIGGER trg_retire_history_writes
BEFORE INSERT OR UPDATE ON backfill_history_messages
FOR EACH STATEMENT EXECUTE FUNCTION refuse_runtime_history_write();
