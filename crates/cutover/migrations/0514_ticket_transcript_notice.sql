-- rollback-compatible: The new trigger-only function revokes its own public EXECUTE and no prior grant.
-- What each ticket's opening notice promised, and Discord's proof that it
-- arrived. transcript_notice holds the terms, fixed before the channel exists.
-- transcript_notice_receipt is NULL before a send, 'unknown' from then on, and
-- the message id once Discord accepted the notice. A ticket without terms is from
-- a release before these columns. Every notice those releases could send said 90
-- days. No rule here reads a message or a transcript.
--
-- A release before these columns posts its 90-day notice in the channel of any
-- open ticket, and it finds that channel only through channel_id. An open two-year
-- ticket therefore keeps its channel in protected_channel_id. That holds whatever
-- anyone changes on Discord.
--
-- Such a release also deletes the channel of an interrupted opening. It cannot do
-- that while the receipt is 'unknown', because the notice may have arrived. Newer
-- releases set the receipt back to NULL when they undo an opening.
SET LOCAL lock_timeout = '5s';
ALTER TABLE tickets
  ADD COLUMN transcript_notice TEXT,
  ADD COLUMN transcript_notice_receipt TEXT,
  ADD COLUMN protected_channel_id TEXT UNIQUE,
  ADD CONSTRAINT tickets_transcript_notice_check
    CHECK (CASE WHEN transcript_notice IS NULL THEN transcript_notice_receipt IS NULL
           ELSE transcript_notice IN ('90 days', '2 years')
             AND COALESCE(transcript_notice_receipt, 'unknown') ~ '^(unknown|[1-9][0-9]*)$' END) NOT VALID,
  ADD CONSTRAINT tickets_notice_progress_check
    CHECK (CASE WHEN transcript_notice IS NULL THEN true
           WHEN transcript_notice_receipt IS NULL THEN status NOT IN ('open', 'closing')
           WHEN transcript_notice_receipt = 'unknown' THEN status = 'creating'
           ELSE true END) NOT VALID,
  ADD CONSTRAINT tickets_protected_channel_check
    CHECK (CASE WHEN transcript_notice = '2 years' AND status = 'open'
           THEN channel_id IS NULL AND protected_channel_id IS NOT NULL
           ELSE protected_channel_id IS NULL END) NOT VALID;
-- The receipt that the transcript's deadline rests on. Older releases leave it NULL.
ALTER TABLE ticket_transcripts ADD COLUMN notice_receipt TEXT;

-- An older release saves every transcript under its own 90-day terms. It cannot
-- present a two-year ticket's receipt, so refuse its transcript. A ticket whose
-- notice is not proven to have arrived saves no transcript in any release.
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
