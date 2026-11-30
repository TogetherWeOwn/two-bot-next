-- Private query on the bot database. Bind $1 to the guild snowflake and
-- $2 to a Steam app ID, or NULL for per-game totals across all apps.
WITH bounds AS (
    SELECT statement_timestamp() AS until, statement_timestamp() - INTERVAL '336 hours' AS since
), library AS (
    SELECT discord_user_id, app_id, playtime_forever_min, playtime_2w_min
    FROM public.steam_member_games AS game
    WHERE guild_id = $1 AND ($2::bigint IS NULL OR app_id = $2)
      AND NOT EXISTS (
          SELECT 1 FROM public.retention_deletion_requests AS deletion
          WHERE deletion.guild_id = game.guild_id AND deletion.user_id = game.discord_user_id
            AND deletion.status = 'pending'
      )
), owners AS (
    SELECT DISTINCT discord_user_id FROM library
), presence AS (
    SELECT capture.user_id,
           bool_or(capture.presence_status IN ('online', 'idle', 'dnd')) AS observed_online,
           bool_or(capture.activity_type = 0) AS observed_playing
    FROM public.event_store AS capture
    JOIN owners ON owners.discord_user_id = capture.user_id
    CROSS JOIN bounds
    WHERE capture.guild_id = $1 AND capture.event_type = 'PRESENCE_UPDATE'
      AND capture.event_time >= bounds.since AND capture.event_time <= bounds.until
    GROUP BY capture.user_id
), voice_ends AS (
    SELECT event.member_id,
           EXTRACT(EPOCH FROM (event.occurred_at::timestamptz - bounds.since)) AS seconds_in_window,
           CASE WHEN pg_input_is_valid(event.metadata, 'jsonb') THEN event.metadata::jsonb END AS payload
    FROM public.events AS event
    JOIN owners ON owners.discord_user_id = event.member_id
    CROSS JOIN bounds
    WHERE event.guild_id = $1 AND event.event_type IN ('voice_session_end', 'voice_session_ended')
      AND event.occurred_at::timestamptz >= bounds.since AND event.occurred_at::timestamptz <= bounds.until
), voice AS (
    SELECT member_id,
           SUM(CASE WHEN payload ->> 'startKnown' = 'true'
                         AND payload ->> 'durationSeconds' ~ '^[0-9]{1,10}$'
               THEN LEAST((payload ->> 'durationSeconds')::bigint, floor(seconds_in_window))
               ELSE 0 END)::bigint AS seconds
    FROM voice_ends
    GROUP BY member_id
)
SELECT library.app_id, library.discord_user_id,
       COUNT(*) AS steam_owners,
       COUNT(*) FILTER (WHERE library.playtime_2w_min > 0) AS steam_recent_players,
       SUM(library.playtime_forever_min) AS steam_lifetime_minutes,
       SUM(library.playtime_2w_min) AS steam_reported_2w_minutes,
       COUNT(*) FILTER (WHERE presence.observed_online) AS discord_online_owners,
       COUNT(*) FILTER (WHERE presence.observed_playing) AS discord_playing_owners,
       COUNT(*) FILTER (WHERE voice.seconds > 0) AS discord_voice_owners,
       COALESCE(SUM(voice.seconds), 0)::bigint AS discord_voice_seconds
FROM library
LEFT JOIN presence ON presence.user_id = library.discord_user_id
LEFT JOIN voice ON voice.member_id = library.discord_user_id
GROUP BY GROUPING SETS ((library.app_id), (library.app_id, library.discord_user_id))
HAVING GROUPING(library.discord_user_id) = 1 OR $2 IS NOT NULL
ORDER BY library.app_id, library.discord_user_id NULLS FIRST;
