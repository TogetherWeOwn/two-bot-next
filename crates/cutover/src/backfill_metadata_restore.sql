-- The forward transaction stamps its raw inserts, daily counts and cursor
-- with the same database instant. Existing raw rows retain their own stamp.
WITH prior AS (
    SELECT day, message_count, updated_at
    FROM jsonb_to_recordset($4::jsonb -> 'days')
        AS d(day date, message_count bigint, updated_at timestamptz)
), raw AS (
    DELETE FROM public.event_store
    WHERE guild_id = $1 AND channel_id = $2 AND event_type = 'MESSAGE_CREATE'
      AND event_time > $3::timestamptz - make_interval(secs => $5::bigint)
      AND event_time <= $3 AND received_at = $3
      AND dedup_key = 'activity:message:' || $1 || ':' || $2 || ':' || message_id
    RETURNING 1
), reverted AS (
    UPDATE public.backfill_metadata_daily_counts d
    SET message_count = p.message_count, updated_at = p.updated_at
    FROM prior p
    WHERE d.guild_id = $1 AND d.channel_id = $2 AND d.updated_at = $3 AND d.day = p.day
    RETURNING 1
), removed AS (
    DELETE FROM public.backfill_metadata_daily_counts d
    WHERE d.guild_id = $1 AND d.channel_id = $2 AND d.updated_at = $3
      AND NOT EXISTS (SELECT FROM prior p WHERE p.day = d.day)
    RETURNING 1
)
SELECT (SELECT count(*) FROM raw),
       (SELECT count(*) FROM reverted) + (SELECT count(*) FROM removed)
