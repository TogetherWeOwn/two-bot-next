SELECT COALESCE(sum(d.message_count), 0)::bigint AS messages,
       count(DISTINCT d.day) AS days,
       min(d.day)::text AS first_day,
       max(d.day)::text AS last_day
FROM public.backfill_metadata_daily_counts d
WHERE d.guild_id = $1
  AND COALESCE((SELECT s.activity_enabled FROM public.guild_analytics_settings s WHERE s.guild_id = $1), true)
  AND NOT EXISTS (SELECT FROM public.retention_guild_purge_queue p WHERE p.guild_id = $1)
