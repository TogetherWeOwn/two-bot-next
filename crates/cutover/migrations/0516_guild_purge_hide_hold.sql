-- A guild purge deletes every leaderboard hide of that guild, and nothing here can
-- show whose they were. purged_guild_ids lists the guilds a purge emptied and names
-- nobody in them. Both services withhold a listed guild's boards, ranks and profile
-- voice line in this database for good. Other guilds keep theirs. A restore keeps
-- the list. A purge before this migration left no trace, so the profile voice line
-- and the Sparks board now also wait for staff confirmation, as both boards do.
-- hides_guild_id is the guild the website's list and the staff confirmation were
-- given for. They speak for no other guild the database comes to serve.
SET LOCAL lock_timeout = '5s';
ALTER TABLE web_contract_meta
    ADD COLUMN purged_guild_ids TEXT[] NOT NULL DEFAULT '{}',
    ADD COLUMN hides_guild_id TEXT;

-- Neither view has its new hold where it already exists. sql/web_v1.sql holds the
-- same views, but no deploy runs that file before the new release starts, so older
-- website releases would read them without it. This replaces them where they exist,
-- as 0515 does, keeping their owners, grants and columns.
DO $migration$
DECLARE
    -- The schema name apply_web_contract uses for the same tables.
    web text := CASE current_schema() WHEN 'public' THEN 'web_v1' ELSE current_schema() || '_web_v1' END;
    definition text := $view$
SELECT m.member_id, t.season_id,
       t.rooms_sparked AS rooms_sparked_season,
       COALESCE(s.rooms_sparked_lifetime, 0) AS rooms_sparked_lifetime,
       COALESCE(s.sparks_joined_lifetime, 0) AS sparks_joined_lifetime,
       t.solo_seed_days AS solo_seed_days_season,
       CASE WHEN s.last_qualified_day >= (now() AT TIME ZONE 'UTC')::date - 1
            THEN s.current_streak_days ELSE 0 END AS current_streak_days,
       COALESCE(s.best_streak_days, 0) AS best_streak_days,
       b.granted_at IS NOT NULL AS is_founding_regular,
       CASE WHEN t.rooms_sparked >= 25 THEN 'beacon'
            WHEN t.rooms_sparked >= 10 THEN 'igniter'
            WHEN t.rooms_sparked >= 3 OR t.solo_seed_days >= 5 THEN 'spark'
            ELSE 'none' END AS lobby_starter_tier,
       web_v1._iso(GREATEST(t.updated_at, s.updated_at, b.granted_at)) AS updated_at
FROM web_v1.contract_meta cm
JOIN members m ON m.guild_id = cm.guild_id
LEFT JOIN member_voice_seeding_stats s ON s.guild_id = m.guild_id AND s.member_id = m.member_id
LEFT JOIN member_badges b ON b.guild_id = m.guild_id AND b.member_id = m.member_id
                         AND b.badge_key = 'founding_regular'
JOIN LATERAL (
  SELECT season_id, sum(sparks_started) AS rooms_sparked,
         count(*) FILTER (WHERE qualified_starter_day) AS solo_seed_days,
         max(updated_at) AS updated_at
  FROM (
    SELECT d.season_id, d.sparks_started, d.qualified_starter_day, d.updated_at
    FROM voice_seeding_daily d
    WHERE d.guild_id = m.guild_id AND d.member_id = m.member_id
      AND d.season_id ~ '^[0-9]{4}-Q[1-4]$'
    UNION ALL
    -- Permanent badges and lifetime totals carry into a quarter before
    -- the member's first activity. Leveling uses the first Monday in UTC.
    SELECT to_char(date_trunc('week', now() AT TIME ZONE 'UTC'), 'YYYY-"Q"Q'), 0, false, NULL
    WHERE s.member_id IS NOT NULL OR b.member_id IS NOT NULL
  ) days
  GROUP BY season_id
) t ON TRUE
WHERE NOT m.is_bot
  AND NOT EXISTS (SELECT 1 FROM member_exclusions e
                  WHERE e.guild_id = m.guild_id AND e.member_id = m.member_id)
  AND NOT EXISTS (SELECT 1 FROM privacy_opt_outs p
                  WHERE p.guild_id = m.guild_id AND p.member_id = m.member_id)
  -- The website applies its own hides to live data and still shows members
  -- their own progress. Read through JSON because the release replay installs
  -- this view before migration 0511 adds the column.
  AND NOT EXISTS (SELECT 1 FROM leaderboard_hides p
                  WHERE p.guild_id = m.guild_id AND p.member_id = m.member_id
                    AND to_jsonb(p) ->> 'source' IS DISTINCT FROM 'web')
  -- As both boards, only once staff confirmed every hide for this guild and no
  -- purge here deleted them (migration 0516). A purge before 0516 left no trace,
  -- so nothing short of that confirmation can show this guild's hides are whole.
  AND EXISTS (SELECT 1 FROM web_contract_meta known
              WHERE known.singleton
                AND to_jsonb(known) ->> 'support_hides_confirmed_at' IS NOT NULL
                AND to_jsonb(known) ->> 'hides_guild_id' = m.guild_id
                AND NOT ((to_jsonb(known) -> 'purged_guild_ids') ? m.guild_id))
$view$;
    hidden text := $view$
SELECT h.member_id
FROM web_v1.contract_meta cm
JOIN leaderboard_hides h ON h.guild_id = cm.guild_id AND h.source <> 'web'
UNION
SELECT p.member_id
FROM web_v1.contract_meta cm
JOIN privacy_opt_outs p ON p.guild_id = cm.guild_id
$view$;
    visibility text := $view$
SELECT cm.guild_id,
       -- Read through JSON so this file still applies before migration 0516 adds
       -- the columns. Until then nothing counts as confirmed.
       COALESCE(meta.support_hides_confirmed_at IS NOT NULL
                AND to_jsonb(meta) ->> 'hides_guild_id' = cm.guild_id
                AND NOT ((to_jsonb(meta) -> 'purged_guild_ids') ? cm.guild_id), false)
         AS support_hides_confirmed,
       CASE WHEN to_jsonb(meta) ->> 'hides_guild_id' = cm.guild_id
            THEN to_char(meta.web_hides_synced_at AT TIME ZONE 'UTC',
                         'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') END AS web_list,
       (SELECT encode(sha256(convert_to(COALESCE(
                   string_agg(h.member_id, ',' ORDER BY h.member_id COLLATE "C"), ''), 'UTF8')), 'hex')
          FROM leaderboard_hides h
         WHERE h.guild_id = cm.guild_id AND h.source = 'web') AS web_hides_digest
FROM web_v1.contract_meta cm
JOIN web_contract_meta meta ON meta.singleton
$view$;
BEGIN
    IF EXISTS (SELECT FROM pg_catalog.pg_class c
               JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
               WHERE n.nspname = web AND c.relname = 'member_voice_seeding') THEN
        EXECUTE format('CREATE OR REPLACE VIEW %I.member_voice_seeding WITH (security_barrier = true) AS ', web)
            || replace(definition, 'web_v1', quote_ident(web));
    END IF;
    IF EXISTS (SELECT FROM pg_catalog.pg_namespace WHERE nspname = web) THEN
        EXECUTE format('CREATE OR REPLACE VIEW %I.leaderboard_hidden_members WITH (security_barrier = true) AS ', web)
            || replace(hidden, 'web_v1', quote_ident(web));
        EXECUTE format('CREATE OR REPLACE VIEW %I.leaderboard_visibility WITH (security_barrier = true) AS ', web)
            || replace(visibility, 'web_v1', quote_ident(web));
    END IF;
END
$migration$;

UPDATE web_contract_meta SET contract_version = '1.4'
 WHERE singleton AND contract_version = '1.3';
