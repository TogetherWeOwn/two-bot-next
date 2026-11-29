-- Derived counts from the bounded historical import, grouped by UTC day.
-- No member ID, message ID, or payload column. Keep the 0409 write fence.
CREATE TABLE public.backfill_metadata_daily_counts (
    guild_id TEXT NOT NULL,
    channel_id TEXT NOT NULL,
    day DATE NOT NULL,
    message_count BIGINT NOT NULL CHECK (message_count > 0),
    updated_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (guild_id, channel_id, day)
);
