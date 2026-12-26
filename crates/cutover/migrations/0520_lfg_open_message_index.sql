-- 0520_lfg_open_message_index: index open LFG posts by (guild_id, channel_id, message_id)
-- so MESSAGE_DELETE / MESSAGE_DELETE_BULK lookups never scan closed history.
--
-- At most 20 open LFG posts exist per guild, so this partial index stays tiny
-- regardless of how many closed posts accumulate. Built inside the migration
-- transaction with a bounded lock timeout (matching 0444/0445 and 0514):
-- CREATE INDEX CONCURRENTLY deadlocks parallel disposable-database test
-- migrators queued on SQLx's advisory lock (40P01).
-- Rollback: older releases ignore this index; DROP INDEX IF EXISTS
-- idx_lfg_posts_open_message removes it cleanly.
SET LOCAL lock_timeout = '5s';
CREATE INDEX IF NOT EXISTS idx_lfg_posts_open_message
    ON lfg_posts (guild_id, channel_id, message_id)
    WHERE status = 'open' AND message_id IS NOT NULL;
