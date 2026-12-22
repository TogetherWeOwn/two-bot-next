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

-- The deadline of each server purge that a run finished, without the server. Only a
-- look after the commit can tell whether the purge was late. That look deletes the
-- row, and adds the alert first if it was.
CREATE TABLE retention_finished_purges (
    due_at TIMESTAMPTZ NOT NULL
);

-- Which alert already covers a queued purge.
-- Rollback: older builds ignore both tables and both columns.
ALTER TABLE retention_guild_purge_queue
    ADD COLUMN alerted_unconfirmed BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN alerted_overdue BOOLEAN NOT NULL DEFAULT FALSE;
