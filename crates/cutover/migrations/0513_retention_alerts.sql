-- Retention alerts that wait for delivery (#3310). A row holds two counts and
-- names no server or member. The bot deletes it once the receiver has it.
CREATE TABLE retention_alerts (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    guild_purges_unconfirmed BIGINT NOT NULL CHECK (guild_purges_unconfirmed >= 0),
    guild_purges_overdue BIGINT NOT NULL CHECK (guild_purges_overdue >= 0),
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    CHECK (guild_purges_unconfirmed > 0 OR guild_purges_overdue > 0)
);

-- A random name for each removal, so that the table below needs no server. A return
-- replaces its row by one whose guild_id is 'returned:late:' or 'returned:in-time:' and
-- a random name. The next run deletes that.
-- Rollback: older builds ignore this column and both tables.
ALTER TABLE retention_guild_purge_queue
    ADD COLUMN removal_id UUID NOT NULL DEFAULT gen_random_uuid();

-- What the retention runs found out about each removal. A run adds the row before it
-- asks whether the bot is gone, so an answer that is lost leaves a trace. The row
-- outlives the queued purge until every alert that it calls for is stored.
CREATE TABLE retention_purge_checks (
    removal_id UUID PRIMARY KEY,
    -- Once the purge finished: infinity if that was in time, -infinity if not.
    due_at TIMESTAMPTZ NOT NULL,
    finished BOOLEAN NOT NULL DEFAULT FALSE,
    -- Could the bot still have been in the server? 'asked' until the run stores its
    -- answer. 'yes' calls for an alert.
    unconfirmed TEXT NOT NULL CHECK (unconfirmed IN ('no', 'asked', 'yes', 'alerted')),
    -- Has an alert counted this removal after its 72 hours passed?
    overdue_alerted BOOLEAN NOT NULL DEFAULT FALSE
);

-- Did a member deletion meet its 72 hours? completed_at cannot say so alone, because it
-- is from before the commit. A run looks after the commit and changes 'open' to
--   'met'      the deletion was there before the deadline
--   'missed'   the deadline came first
--   'unknown'  completed_at is in time, but nobody looked until the deadline was over
-- NULL is a request that was completed in time, by its own times, before this column
-- existed. One that was late, or less than ten minutes early, stays 'open' for the first
-- run. The job stopped a run after two minutes.
--
-- review_id is the name of a request in the reviews of missed deadlines, which leave the
-- database. It is random and names no server or member. The row keeps it in a backup.
-- Rollback: older builds ignore both columns.
ALTER TABLE retention_deletion_requests
    ADD COLUMN deadline_state TEXT DEFAULT 'open'
        CHECK (deadline_state IN ('open', 'met', 'missed', 'unknown')),
    ADD COLUMN review_id UUID NOT NULL DEFAULT gen_random_uuid();
UPDATE retention_deletion_requests SET deadline_state = NULL
WHERE completed_at < requested_at + interval '72 hours' - interval '10 minutes';

-- The bot needs both tables as soon as they exist, and the role plan is not part of a
-- deploy. The read-only role gets nothing, because removal_id links a check to a server.
DO $runtime_grants$
BEGIN
    IF EXISTS (SELECT FROM pg_roles WHERE rolname = 'two_bot_runtime') THEN
        GRANT SELECT, INSERT, UPDATE, DELETE ON retention_alerts, retention_purge_checks TO two_bot_runtime;
    END IF;
END
$runtime_grants$;
