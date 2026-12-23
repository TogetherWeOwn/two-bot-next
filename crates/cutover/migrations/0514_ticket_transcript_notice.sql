-- rollback-compatible: The new trigger-only function revokes its own public EXECUTE and no prior grant.
-- What each ticket's opening notice promised, and Discord's proof that it
-- arrived. transcript_notice holds the terms, fixed before the channel exists.
-- transcript_notice_receipt is NULL before a send, 'unknown' from then on, and
-- the message id once Discord accepted the notice. A ticket without terms is from
-- a release before these columns. Every notice those releases could send said 90
-- days. No rule here reads a message or a transcript.
SET LOCAL lock_timeout = '5s';
ALTER TABLE tickets
  ADD COLUMN transcript_notice TEXT,
  ADD COLUMN transcript_notice_receipt TEXT,
  ADD CONSTRAINT tickets_transcript_notice_check
    CHECK (CASE WHEN transcript_notice IS NULL THEN transcript_notice_receipt IS NULL
           ELSE transcript_notice IN ('90 days', '2 years')
             AND COALESCE(transcript_notice_receipt, 'unknown') ~ '^(unknown|[1-9][0-9]*)$' END) NOT VALID,
  ADD CONSTRAINT tickets_open_needs_receipt_check
    CHECK (transcript_notice IS NULL OR status NOT IN ('open', 'closing')
           OR COALESCE(transcript_notice_receipt, 'unknown') <> 'unknown') NOT VALID;
-- The receipt that the transcript's deadline rests on. Older releases leave it NULL.
ALTER TABLE ticket_transcripts ADD COLUMN notice_receipt TEXT;

-- An older release closes every ticket under its own 90-day terms and then
-- deletes the channel. It cannot present a two-year ticket's receipt, so refuse
-- its transcript. That release then reopens the ticket. A ticket whose notice is
-- not proven to have arrived saves no transcript in any release.
CREATE FUNCTION ticket_transcript_keep_promise() RETURNS trigger
LANGUAGE plpgsql VOLATILE SET search_path = pg_catalog, pg_temp AS $$
DECLARE
    terms text;
    receipt text;
BEGIN
    EXECUTE format('SELECT transcript_notice, transcript_notice_receipt FROM %I.tickets WHERE id = $1', TG_TABLE_SCHEMA)
        INTO terms, receipt USING NEW.ticket_id;
    IF terms IS NULL
        OR (receipt <> 'unknown' AND (terms = '90 days' OR NEW.notice_receipt = receipt)) THEN
        RETURN NEW;
    END IF;
    RAISE EXCEPTION 'this release cannot prove the period ticket % was promised', NEW.ticket_id
        USING ERRCODE = '55000', HINT = 'Close the ticket after the bot is rolled forward.';
END;
$$;

REVOKE ALL ON FUNCTION ticket_transcript_keep_promise() FROM PUBLIC;

CREATE TRIGGER trg_ticket_transcript_keep_promise
BEFORE INSERT ON ticket_transcripts
FOR EACH ROW EXECUTE FUNCTION ticket_transcript_keep_promise();
