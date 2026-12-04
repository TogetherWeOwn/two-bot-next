WITH two_bot_event_store_rollup_bucket AS (
    SELECT $2::timestamptz AS ending,
           $2 - $3::int * interval '24 hours' AS starting,
           $2 - $4::int * interval '24 hours' AS oldest,
           interval '12 hours' AS max_voice_gap
), settings AS (
    SELECT COALESCE(s.activity_enabled, true) AS activity,
           COALESCE(s.voice_enabled, true) AS voice
    FROM (VALUES ($1::text)) AS g(id)
    LEFT JOIN guild_analytics_settings s ON s.guild_id = g.id
    WHERE NOT EXISTS (SELECT FROM retention_guild_purge_queue p WHERE p.guild_id = g.id)
), captured AS MATERIALIZED (
    SELECT e.id, e.event_type, e.event_time, e.user_id, e.channel_id, e.message_id,
           e.actor_id, e.target_id, e.inviter_id,
           split_part(e.dedup_key, ':', 3) AS gateway_session
    FROM event_store e CROSS JOIN two_bot_event_store_rollup_bucket b CROSS JOIN settings s
    WHERE e.guild_id = $1 AND e.event_time < b.ending AND e.event_time >= b.oldest
      AND e.event_type IN ('MESSAGE_CREATE', 'GUILD_MEMBER_ADD', 'GUILD_MEMBER_REMOVE', 'VOICE_STATE_UPDATE')
      AND CASE WHEN e.event_type = 'VOICE_STATE_UPDATE'
          THEN s.voice AND e.dedup_key LIKE 'voice-presence:%'
               AND e.event_time >= b.starting - b.max_voice_gap
          ELSE s.activity AND e.event_time >= b.starting END
      AND e.user_id IS NOT NULL
    LIMIT $5
), eligible AS MATERIALIZED (
    SELECT c.*
    FROM captured c
    WHERE NOT EXISTS (
        SELECT FROM privacy_opt_outs o WHERE o.guild_id = $1
        AND o.member_id IN (c.user_id, c.actor_id, c.target_id, c.inviter_id)
    )
      AND NOT EXISTS (
        SELECT FROM retention_deletion_requests d WHERE d.guild_id = $1
        AND d.user_id IN (c.user_id, c.actor_id, c.target_id, c.inviter_id)
        AND (d.status = 'pending' OR c.event_time <= d.completed_at)
    )
), messages AS MATERIALIZED (
    -- Older writer keys can differ from live capture and history backfill.
    SELECT DISTINCT ON (message_id) user_id, channel_id FROM eligible
    WHERE event_type = 'MESSAGE_CREATE' AND message_id IS NOT NULL AND channel_id IS NOT NULL
    ORDER BY message_id, event_time, id
), voice_states AS (
    SELECT user_id, channel_id, event_time,
           lead(event_time) OVER (
               PARTITION BY user_id, gateway_session ORDER BY event_time, id
           ) AS following
    FROM eligible WHERE event_type = 'VOICE_STATE_UPDATE'
), voice AS MATERIALIZED (
    SELECT user_id, channel_id,
           extract(epoch FROM following - greatest(event_time, b.starting)) AS seconds
    FROM voice_states CROSS JOIN two_bot_event_store_rollup_bucket b
    WHERE channel_id IS NOT NULL AND following > greatest(event_time, b.starting)
      AND following <= event_time + b.max_voice_gap
), top_text AS (
    SELECT channel_id, count(*) AS total FROM messages GROUP BY channel_id
    ORDER BY total DESC, channel_id LIMIT 5
), top_voice AS (
    SELECT channel_id, floor(sum(seconds))::bigint AS total FROM voice GROUP BY channel_id
    ORDER BY total DESC, channel_id LIMIT 5
)
SELECT (SELECT count(*) FROM messages) AS messages,
       (SELECT coalesce(floor(sum(seconds)), 0)::bigint FROM voice) AS voice_seconds,
       (SELECT count(*) FROM (SELECT user_id FROM messages UNION SELECT user_id FROM voice) a)
           AS active_members,
       count(*) FILTER (WHERE event_type = 'GUILD_MEMBER_ADD') AS joins,
       count(*) FILTER (WHERE event_type = 'GUILD_MEMBER_REMOVE') AS leaves,
       (SELECT coalesce(jsonb_agg(t ORDER BY total DESC, channel_id), '[]') FROM top_text t)
           AS text_channels,
       (SELECT coalesce(jsonb_agg(v ORDER BY total DESC, channel_id), '[]') FROM top_voice v)
           AS voice_channels,
       (SELECT count(*) FROM captured) AS input_rows
FROM eligible
