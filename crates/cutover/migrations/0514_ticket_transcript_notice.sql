-- rollback-compatible: The new trigger-only function revokes its own public EXECUTE and no prior grant.
-- The retention period this ticket's opening notice stated. NULL is a ticket
-- from a release before this column. Every such notice said 90 days.
SET LOCAL lock_timeout = '5s';
ALTER TABLE tickets
  ADD COLUMN transcript_notice TEXT,
  ADD CONSTRAINT tickets_transcript_notice_check
    CHECK (transcript_notice IN ('90 days', '2 years')) NOT VALID;

-- After a rollback, a release before this column saves every transcript with a
-- 90-day deadline and then deletes the channel. It can also have posted its own
-- 90-day notice in a ticket that was told two years. A complete transcript
-- without that notice gets the two-year deadline. Otherwise only the channel can
-- settle the period, so refuse the close. That release then reopens the ticket.
CREATE FUNCTION ticket_transcript_keep_promise() RETURNS trigger
LANGUAGE plpgsql VOLATILE SET search_path = pg_catalog, pg_temp AS $$
DECLARE
    notice text;
    closed timestamp := NEW.created_at::timestamptz AT TIME ZONE 'UTC';
    ends timestamp := closed + interval '2 years';
BEGIN
    EXECUTE format('SELECT transcript_notice FROM %I.tickets WHERE id = $1', TG_TABLE_SCHEMA)
        INTO notice USING NEW.ticket_id;
    IF notice IS DISTINCT FROM '2 years'
        OR NEW.purge_after::timestamptz > NEW.created_at::timestamptz + interval '2160 hours' THEN
        RETURN NEW;
    END IF;
    IF position('Transcripts are retained for 90 days after closing.' IN NEW.content) > 0
        OR NEW.content LIKE '%[transcript truncated]' THEN
        RAISE EXCEPTION 'this transcript cannot settle the period ticket % was promised', NEW.ticket_id
            USING ERRCODE = '55000', HINT = 'Close the ticket after the bot is rolled forward.';
    END IF;
    -- Two years from 29 February end as 1 March begins.
    IF extract(day FROM ends) <> extract(day FROM closed) THEN
        ends := date_trunc('day', ends) + interval '1 day';
    END IF;
    NEW.purge_after := to_char(ends, 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"');
    RETURN NEW;
END;
$$;

REVOKE ALL ON FUNCTION ticket_transcript_keep_promise() FROM PUBLIC;

CREATE TRIGGER trg_ticket_transcript_keep_promise
BEFORE INSERT ON ticket_transcripts
FOR EACH ROW EXECUTE FUNCTION ticket_transcript_keep_promise();
