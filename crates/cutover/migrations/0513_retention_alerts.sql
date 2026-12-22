-- Retention alerts that wait for delivery (#3310). A row holds two counts and
-- names no server or member. The bot deletes it once the receiver has it.
--
-- The two columns say which alert already covers a queued purge.
-- Rollback: older builds ignore the table and the columns.
CREATE TABLE retention_alerts (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    guild_purges_unconfirmed BIGINT NOT NULL CHECK (guild_purges_unconfirmed >= 0),
    guild_purges_overdue BIGINT NOT NULL CHECK (guild_purges_overdue >= 0),
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    next_attempt_at TIMESTAMPTZ NOT NULL,
    CHECK (guild_purges_unconfirmed > 0 OR guild_purges_overdue > 0)
);

ALTER TABLE retention_guild_purge_queue
    ADD COLUMN alerted_unconfirmed BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN alerted_overdue BOOLEAN NOT NULL DEFAULT FALSE;
