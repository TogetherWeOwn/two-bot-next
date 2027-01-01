-- Prebuild on live databases with migration-candidates/lfg_open_message_index.sql.
-- SQLx migrators waiting on the advisory lock can hold snapshots needed by
-- a concurrent build. Fresh databases can build the empty index inline.
-- Include posts still waiting for Discord to return their message ID.
-- Rollback: older releases ignore the index.
SET LOCAL lock_timeout = '5s';
DO $check$
BEGIN
    IF EXISTS (
        SELECT FROM pg_index
        WHERE indexrelid = to_regclass('idx_lfg_posts_open_message') AND NOT indisvalid
    ) THEN
        RAISE EXCEPTION 'Interrupted LFG index build. See docs/migrations.md before retrying.';
    END IF;
END;
$check$;
CREATE INDEX IF NOT EXISTS idx_lfg_posts_open_message
    ON lfg_posts (guild_id, channel_id, message_id)
    WHERE status = 'open';
