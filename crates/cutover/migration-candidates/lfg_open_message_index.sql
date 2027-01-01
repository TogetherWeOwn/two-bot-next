-- no-transaction
-- Run before 0520 on live databases. Keep the concurrent build outside
-- SQLx's migration lock, which other sessions can wait on with open snapshots.
CREATE INDEX CONCURRENTLY idx_lfg_posts_open_message
    ON lfg_posts (guild_id, channel_id, message_id)
    WHERE status = 'open';
