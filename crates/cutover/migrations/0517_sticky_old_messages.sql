-- Messages of a sticky that the bot no longer wants in the channel (#3657). The statement
-- that replaces or removes the sticky adds the row. The bot deletes the row once Discord
-- confirms that the message is gone, so a restart or /sticky-remove cannot lose it.
-- Rollback: older builds ignore this table.
CREATE TABLE sticky_old_messages (
    guild_id TEXT NOT NULL,
    channel_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    -- 'new' until a try fails. 'pending' is tried again at next_attempt_at. Discord refused
    -- 'refused', which waits for a restart or for a confirmed delete in the same channel.
    state TEXT NOT NULL DEFAULT 'new' CHECK (state IN ('new', 'pending', 'refused')),
    -- Tries without a clear answer. Each one doubles the pause before the next.
    failures INTEGER NOT NULL DEFAULT 0,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    -- The bot tries once right after it adds the row. This is later than that try can end.
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp() + interval '10 seconds',
    PRIMARY KEY (channel_id, message_id)
);

-- Retention also discovers guilds whose only remaining rows were refused.
CREATE INDEX sticky_cleanup_guild ON sticky_old_messages (guild_id);
CREATE INDEX sticky_cleanup_due ON sticky_old_messages (guild_id, next_attempt_at)
    WHERE state <> 'refused';

-- The bot needs the table as soon as it exists, and the role plan is not part of a deploy.
DO $runtime_grants$
BEGIN
    IF EXISTS (SELECT FROM pg_roles WHERE rolname = 'two_bot_runtime') THEN
        GRANT SELECT, INSERT, UPDATE, DELETE ON sticky_old_messages TO two_bot_runtime;
    END IF;
END
$runtime_grants$;
