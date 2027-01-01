-- The `web_v1` contract: everything the website is allowed to read.
--
-- Ported from legacy two-bot `sql/web_v1.sql` (frozen `main` @ `d5d11793`)
-- for TOG-10090. Table and column names are the legacy names unchanged; the
-- tables live in migration 0300 (`crates/cutover/migrations`) plus the funnel
-- tables in 0001. If this file and a prose doc ever disagree, this file is
-- what is running and the doc is the bug.
--
-- Why this is not a migration
-- ---------------------------
-- A migration is immutable by rule. A contract view is not: `v1.0 -> v1.1`
-- adds a column to an existing view, and that is an edit to this file, not a
-- new file. So the tables live in migrations and the views live here, applied
-- with CREATE OR REPLACE by `two_bot_core::website_store::apply_web_contract`.
-- Applying it twice is a no-op.
--
-- No deploy runs this file on an existing database. An edited view reaches
-- production only through a migration that replaces it, as 0515 does.
--
-- That also gives us a free guard rail. CREATE OR REPLACE VIEW can append a
-- column but cannot rename, reorder, remove or retype one. So a change that
-- would silently break the website FAILS here, loudly, at deploy time - and a
-- failure in this file is the signal that the change needs a `web_v2` schema
-- rather than an edit.
--
-- Schema name
-- -----------
-- `web_v1` is substituted by the applier
-- (`two_bot_core::website_store::apply_web_contract`) so a test database can
-- hold its own copy alongside other test schemas. In production the
-- substitution is the identity and this file is byte-for-byte what runs.
--
-- Table names are deliberately unqualified: they resolve through search_path
-- to whichever schema the bot's own tables live in, and Postgres freezes that
-- resolution into the view when it is created.

CREATE SCHEMA IF NOT EXISTS web_v1;

-- ---------------------------------------------------------------------------
-- Internal helpers. NOT part of the contract - do not call these from the
-- website. They are in this schema only because the website's role has USAGE
-- here and nowhere else.
-- ---------------------------------------------------------------------------

-- Parse an ISO-8601 text timestamp, returning NULL rather than raising if the
-- text is not a timestamp.
--
-- Every timestamp we store is written by an emitter as UTC millis ISO-8601
-- (the `toISOString` shape) so this should never fire. It exists because the
-- alternative failure mode is unacceptable: one malformed row would turn
-- `SELECT * FROM web_v1.live_counts` into an error, and the landing page's
-- whole job is to not do that. A bad row should cost us one null, not the page.
CREATE OR REPLACE FUNCTION web_v1._ts(t text) RETURNS timestamptz
  LANGUAGE plpgsql IMMUTABLE STRICT AS $fn$
BEGIN
  RETURN t::timestamptz;
EXCEPTION WHEN others THEN
  RETURN NULL;
END;
$fn$;

-- The reverse direction, for the columns the funnel migrations store as real
-- timestamptz: render them back as exactly the ISO-8601 UTC string the
-- contract has always published. The website reads v1 columns as text and the
-- guarantee that they never retype outlives the storage underneath.
-- 'MS' always prints three digits, matching toISOString(), which wrote every
-- value the TEXT columns ever held.
CREATE OR REPLACE FUNCTION web_v1._iso(t timestamptz) RETURNS text
  LANGUAGE sql IMMUTABLE STRICT AS $fn$
  SELECT to_char(t AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')
$fn$;

-- Same idea for the JSON metadata blob.
CREATE OR REPLACE FUNCTION web_v1._json(t text) RETURNS jsonb
  LANGUAGE plpgsql IMMUTABLE STRICT AS $fn$
BEGIN
  RETURN t::jsonb;
EXCEPTION WHEN others THEN
  RETURN NULL;
END;
$fn$;

-- ---------------------------------------------------------------------------
-- contract_meta - always exactly one row
-- ---------------------------------------------------------------------------
CREATE OR REPLACE VIEW web_v1.contract_meta AS
SELECT
  cm.contract_version,
  -- Prefer what the bot recorded; fall back to what the data says, so this is
  -- useful on day one, before anything has written the column.
  COALESCE(
    cm.guild_id,
    (SELECT g.guild_id FROM guild_counters g
      ORDER BY g.human_member_count_at DESC NULLS LAST, g.guild_id LIMIT 1),
    (SELECT mm.guild_id FROM members mm
      GROUP BY mm.guild_id ORDER BY count(*) DESC, mm.guild_id LIMIT 1)
  ) AS guild_id
FROM web_contract_meta cm;

-- ---------------------------------------------------------------------------
-- live_counts - always exactly one row, even when every value in it is null
-- ---------------------------------------------------------------------------
--
-- The staleness ceilings are applied HERE rather than by the collector, so a
-- stopped collector ages its own numbers out. If the ceiling lived in the
-- writer, a bot that died at 09:00 would still be publishing 09:00's count on
-- Tuesday.
--
--   online_count        goes null after 15 minutes - presence is volatile.
--   human_member_count  goes null after 24 hours   - membership barely moves.
--
-- The timestamps are returned unconditionally, including when the value beside
-- them has aged out. The website needs "we last knew at 09:00" to render the
-- degraded state honestly.
CREATE OR REPLACE VIEW web_v1.live_counts AS
SELECT
  CASE WHEN web_v1._ts(c.human_member_count_at) > now() - interval '24 hours'
       THEN c.human_member_count END AS human_member_count,
  CASE WHEN web_v1._ts(c.online_count_at) > now() - interval '15 minutes'
       THEN c.online_count END AS online_count,
  c.human_member_count_at AS counts_updated_at,
  c.online_count_at       AS online_updated_at
FROM (SELECT 1) AS anchor(one)
-- LEFT JOIN LATERAL, not a plain select: this is what makes "always exactly one
-- row" true when guild_counters is empty. An empty table must still answer.
LEFT JOIN LATERAL (
  SELECT g.* FROM guild_counters g
  ORDER BY g.human_member_count_at DESC NULLS LAST, g.guild_id
  LIMIT 1
) c ON TRUE;

-- ---------------------------------------------------------------------------
-- rank_counts - always two rows, Prospect then Member
-- ---------------------------------------------------------------------------
CREATE OR REPLACE VIEW web_v1.rank_counts AS
SELECT
  l.rank_key,
  l.rank_label,
  l.rank_order,
  CASE WHEN web_v1._ts(s.snapshot_at) > now() - interval '24 hours'
       THEN s.member_count END AS member_count,
  CASE WHEN web_v1._ts(s.snapshot_at) > now() - interval '24 hours'
       THEN s.holders_count END AS holders_count,
  s.snapshot_at
FROM rank_ladder l
LEFT JOIN LATERAL (
  SELECT r.* FROM rank_snapshots r
  WHERE r.rank_key = l.rank_key
  ORDER BY r.snapshot_at DESC
  LIMIT 1
) s ON TRUE
-- Rows of ranks that left the ladder stay in storage but are never published.
WHERE l.rank_key IN ('prospect', 'member')
ORDER BY l.rank_order;

-- ---------------------------------------------------------------------------
-- rank_ladder - one row per rung, the Discord role id behind each rank
-- ---------------------------------------------------------------------------
--
-- Thin on purpose: rank_counts carries the aggregates, this carries the rung's
-- role id so rank cards can point at the Discord role. role_id stays NULL
-- until the rank collector matches the rung to a guild role; a NULL is an
-- unmatched rung, never a missing one.
CREATE OR REPLACE VIEW web_v1.rank_ladder AS
SELECT rank_key, role_id FROM rank_ladder
WHERE rank_key IN ('prospect', 'member');

-- ---------------------------------------------------------------------------
-- members - one row per human member, for profile pages
-- ---------------------------------------------------------------------------
--
-- Deliberately thin. No usernames or avatars: we do not store them, so a
-- profile page resolves the display name from Discord at render time. No
-- last_active_at, no message counts.
--
-- People who have left stay in this view with is_current_member = false.
-- Dropping them would quietly flatter our retention numbers.
CREATE OR REPLACE VIEW web_v1.members AS
SELECT
  m.member_id,
  web_v1._iso(m.joined_at) AS joined_at,
  -- Precomputed so the website is not doing date maths, and so "tenure" means
  -- the same thing on every page.
  CASE WHEN m.joined_at IS NOT NULL
       THEN GREATEST(
              0,
              (now() AT TIME ZONE 'UTC')::date
                - (m.joined_at AT TIME ZONE 'UTC')::date
            )
       END AS tenure_days,
  CASE WHEN mr.rank_key IN ('prospect', 'member')
       THEN mr.rank_key END AS rank_key,
  (m.left_at IS NULL) AS is_current_member
FROM members m
LEFT JOIN member_ranks mr
       ON mr.guild_id = m.guild_id AND mr.member_id = m.member_id
WHERE NOT m.is_bot
  AND NOT EXISTS (
    SELECT 1
      FROM member_exclusions me
     WHERE me.guild_id = m.guild_id AND me.member_id = m.member_id
  );

-- ---------------------------------------------------------------------------
-- member_milestones - the event history a profile is allowed to show
-- ---------------------------------------------------------------------------
--
-- The whitelist is the entire point. Adding a milestone type is a contract
-- version bump and an edit to this WHERE clause, not something that happens by
-- accident because a new event type started being emitted. Otherwise "first
-- message at 14:02" ends up on a public page one day without anyone deciding
-- that it should.
--
-- 'rank_changed' is listed before anything emits it. That is intentional: the
-- rank collector can start emitting without this view - and therefore the
-- contract - needing a change.
CREATE OR REPLACE VIEW web_v1.member_milestones AS
SELECT
  e.member_id,
  CASE e.event_type
    WHEN 'member_join'  THEN 'joined'
    WHEN 'member_leave' THEN 'left'
    ELSE 'rank_changed'
  END AS milestone,
  web_v1._iso(e.occurred_at) AS occurred_at,
  CASE WHEN e.event_type = 'rank_changed'
       THEN web_v1._json(e.metadata) ->> 'rank_key' END AS detail
FROM events e
JOIN members m ON m.guild_id = e.guild_id AND m.member_id = e.member_id
WHERE e.member_id IS NOT NULL
  AND NOT m.is_bot
  AND e.event_type IN ('member_join', 'member_leave', 'rank_changed');

-- ---------------------------------------------------------------------------
-- upcoming_events / next_event
-- ---------------------------------------------------------------------------
--
-- Zero rows means there is no next event. That is a correct answer, and the
-- view will never invent a placeholder to avoid an empty result. The designed
-- empty state has to be reachable in production, not only in a mockup.
CREATE OR REPLACE VIEW web_v1.upcoming_events AS
SELECT
  se.event_id,
  se.name,
  se.starts_at,
  se.channel_id,
  se.description
FROM scheduled_events se
WHERE se.status IN ('scheduled', 'active')
  AND web_v1._ts(se.starts_at) < now() + interval '90 days'
  -- An event that has already started is still the one to show, until Discord
  -- moves it off 'active'.
  AND (se.status = 'active' OR web_v1._ts(se.starts_at) >= now())
ORDER BY se.starts_at;

CREATE OR REPLACE VIEW web_v1.next_event AS
SELECT ue.* FROM web_v1.upcoming_events ue ORDER BY ue.starts_at LIMIT 1;

-- ---------------------------------------------------------------------------
-- funnel_daily / funnel_by_source - AUTHENTICATED STAFF PAGES ONLY
-- ---------------------------------------------------------------------------
--
-- These exist so the website can render the growth dashboard. They are not for
-- the public site: growth framing does not belong on public pages, and these
-- numbers are what they are. Accurate and self-defeating at the same time.
--
-- Aggregate and guild-level. No member ids leave through here.
CREATE OR REPLACE VIEW web_v1.funnel_daily AS
SELECT
  -- The same UTC day cut the ISO string used before the funnel tables moved
  -- to timestamptz.
  to_char(e.occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD') AS day,
  count(*) FILTER (WHERE e.event_type = 'member_join')          AS joins,
  count(*) FILTER (WHERE e.event_type = 'member_leave')         AS leaves,
  count(*) FILTER (WHERE e.event_type = 'first_message')        AS first_messages,
  count(*) FILTER (WHERE e.event_type = 'first_voice_session')  AS first_voice_sessions,
  count(*) FILTER (WHERE e.event_type = 'member_join')
    - count(*) FILTER (WHERE e.event_type = 'member_leave')     AS net_change
FROM events e
LEFT JOIN members m ON m.guild_id = e.guild_id AND m.member_id = e.member_id
WHERE NOT COALESCE(m.is_bot, FALSE)
GROUP BY to_char(e.occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD');

-- `source` values are the funnel writers' source tags. Render 'unknown' as
-- itself; never fold it into a real invite code.
CREATE OR REPLACE VIEW web_v1.funnel_by_source AS
SELECT
  to_char(e.occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD') AS day,
  e.source,
  count(*) AS joins
FROM events e
LEFT JOIN members m ON m.guild_id = e.guild_id AND m.member_id = e.member_id
WHERE e.event_type = 'member_join'
  AND NOT COALESCE(m.is_bot, FALSE)
GROUP BY to_char(e.occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD'), e.source;

-- Voice heat contract 1.1: trailing 28 complete UTC days; all 168 cells.
CREATE OR REPLACE VIEW web_v1.voice_heat AS
WITH bounds AS (
  SELECT
    (date_trunc('day', now() AT TIME ZONE 'UTC') - interval '28 days') AT TIME ZONE 'UTC' AS window_start,
    date_trunc('day', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC' AS window_end
),
scoped AS (
  SELECT h.hour_start_utc, h.samples, h.occupancy_sum, h.last_observed_at
  FROM voice_heat_hours h, bounds b
  WHERE h.hour_start_utc >= b.window_start
    AND h.hour_start_utc < b.window_end
    AND h.samples > 0
),
provenance AS (
  SELECT
    (SELECT count(DISTINCT (hour_start_utc AT TIME ZONE 'UTC')::date) FROM scoped) AS sample_days,
    (SELECT max(last_observed_at) FROM scoped) AS measured_through_ts
),
cells AS (
  SELECT
    ((EXTRACT(ISODOW FROM hour_start_utc AT TIME ZONE 'UTC'))::int - 1) AS dow,
    (EXTRACT(HOUR FROM hour_start_utc AT TIME ZONE 'UTC'))::int AS hour,
    sum(occupancy_sum)::double precision / NULLIF(sum(samples), 0) AS avg_in_voice,
    sum(samples)::double precision / 48.0 AS coverage
  FROM scoped
  GROUP BY 1, 2
),
grid AS (
  SELECT days.dow, hours.hour
  FROM generate_series(0, 6) AS days(dow)
  CROSS JOIN generate_series(0, 23) AS hours(hour)
)
SELECT
  grid.dow,
  grid.hour,
  cells.avg_in_voice,
  provenance.sample_days,
  COALESCE(cells.coverage, 0.0) AS coverage,
  web_v1._iso(provenance.measured_through_ts) AS measured_through,
  CASE WHEN provenance.sample_days >= 14
         AND (SELECT count(*) FROM cells WHERE coverage >= 0.8) = 168
       THEN 'measured' ELSE 'insufficient' END AS source
FROM grid
LEFT JOIN cells ON cells.dow = grid.dow AND cells.hour = grid.hour
CROSS JOIN provenance
ORDER BY grid.dow, grid.hour;

-- Publish the new capability only after the view exists. Both appliers
-- execute this file atomically. Do not overwrite a newer or unknown version.
UPDATE web_contract_meta SET contract_version = '1.1'
 WHERE singleton AND contract_version = '1.0';

-- Voice Seeding contract 1.2 (requires cutover migration 0483).
CREATE OR REPLACE VIEW web_v1.member_voice_seeding
WITH (security_barrier = true) AS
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
                AND NOT ((to_jsonb(known) -> 'purged_guild_ids') ? m.guild_id));

-- Visibility preferences are enforced by the profile projection before
-- either seasonal or lifetime results can be assembled.
CREATE OR REPLACE VIEW web_v1.voice_seeding_leaderboard
WITH (security_barrier = true) AS
SELECT COALESCE(season_id, 'all') AS season_id, member_id,
       CASE WHEN GROUPING(season_id) = 1 THEN max(rooms_sparked_lifetime)::bigint
            ELSE max(rooms_sparked_season) END AS rooms_sparked,
       sum(solo_seed_days_season)::bigint AS solo_seed_days,
       max(current_streak_days) AS current_streak_days,
       bool_or(is_founding_regular) AS is_founding_regular
FROM web_v1.member_voice_seeding
GROUP BY GROUPING SETS ((season_id, member_id), (member_id));

-- A single aggregate row, including before any guild has recorded activity.
CREATE OR REPLACE VIEW web_v1.voice_seeding_guild_summary AS
SELECT l.active_open_lobbies, s.rooms_sparked_30d,
       web_v1._iso(GREATEST(l.updated_at, s.updated_at)) AS updated_at
FROM (
  SELECT count(*) FILTER (WHERE b.status = 'open') AS active_open_lobbies,
         max(b.updated_at) AS updated_at
  FROM lobby_beacons b
  JOIN web_v1.contract_meta cm ON cm.guild_id = b.guild_id
) l
CROSS JOIN (
  SELECT count(*) AS rooms_sparked_30d, max(e.recorded_at) AS updated_at
  FROM voice_spark_events e
  JOIN web_v1.contract_meta cm ON cm.guild_id = e.guild_id
  WHERE e.occurred_at BETWEEN now() - interval '720 hours' AND now()
) s;

-- Publish only after all three views exist. Newer and unknown versions persist.
UPDATE web_contract_meta SET contract_version = '1.2'
 WHERE singleton AND contract_version = '1.1';

-- Guild game activity contract 1.3 (requires cutover migration 0486).
CREATE OR REPLACE VIEW web_v1.guild_game_activity
WITH (security_barrier = true) AS
SELECT catalog.game_slug, catalog.game_name,
       CASE WHEN sample.fresh THEN g.web_active_presence END AS active_presence_count,
       CASE WHEN sample.fresh AND coalesce(settings.voice_enabled, true)
            THEN g.web_active_voice END AS active_voice_count,
       recent.session_count_7d, recent.session_count_30d,
       web_v1._iso(date_trunc('hour', g.web_sample_at, 'UTC')) AS last_active_at
FROM web_contract_meta cm
JOIN game_activity_guild_aggregates g ON g.guild_id = cm.guild_id
-- Keep both public strings fixed. Discord activity labels can be arbitrary.
JOIN (VALUES
  ('Apex Legends', 'apex-legends', 'Apex Legends'),
  ('Counter-Strike 2', 'counter-strike-2', 'Counter-Strike 2'),
  ('Fortnite', 'fortnite', 'Fortnite'),
  ('League of Legends', 'league-of-legends', 'League of Legends'),
  ('Minecraft', 'minecraft', 'Minecraft'),
  ('Rocket League', 'rocket-league', 'Rocket League'),
  ('VALORANT', 'valorant', 'Valorant'),
  ('War Thunder', 'war-thunder', 'War Thunder')
) catalog(discord_title, game_slug, game_name) ON catalog.discord_title = g.game
LEFT JOIN guild_analytics_settings settings ON settings.guild_id = cm.guild_id
CROSS JOIN LATERAL (
  SELECT g.web_sample_at >= statement_timestamp() - interval '70 minutes'
         AND NOT EXISTS (
           SELECT 1 FROM privacy_opt_outs p
           WHERE p.guild_id = cm.guild_id AND p.opted_out_at > g.web_sample_at
           UNION ALL
           SELECT 1 FROM privacy_opt_out_audit a
           WHERE a.guild_id = cm.guild_id AND a.opted_out_at > g.web_sample_at
         ) AS fresh,
         (statement_timestamp() AT TIME ZONE 'UTC')::date - DATE '1970-01-01' AS today
) sample
CROSS JOIN LATERAL (
  SELECT coalesce(sum(value::bigint) FILTER (WHERE key::integer >= sample.today - 6), 0)::bigint AS session_count_7d,
         coalesce(sum(value::bigint), 0)::bigint AS session_count_30d
  FROM jsonb_each_text(g.web_sessions_by_day)
  WHERE key::integer BETWEEN sample.today - 29 AND sample.today
) recent
WHERE cm.singleton AND coalesce(settings.presence_enabled, true)
  AND g.web_sample_at <= statement_timestamp()
  AND (recent.session_count_30d > 0 OR (sample.fresh AND g.web_active_presence IS NOT NULL));

UPDATE web_contract_meta SET contract_version = '1.3'
 WHERE singleton AND contract_version = '1.2';

-- Leaderboard hides contract 1.4 (requires cutover migration 0511).
-- Members the website must leave out of every board, count and lookup: saved
-- Discord hides, hides set by staff, and analytics opt-outs.
CREATE OR REPLACE VIEW web_v1.leaderboard_hidden_members
WITH (security_barrier = true) AS
SELECT h.member_id
FROM web_v1.contract_meta cm
JOIN leaderboard_hides h ON h.guild_id = cm.guild_id AND h.source <> 'web'
UNION
SELECT p.member_id
FROM web_v1.contract_meta cm
JOIN privacy_opt_outs p ON p.guild_id = cm.guild_id;

-- Whether hides are known. The website withholds its boards until staff have
-- confirmed that earlier support hides are recorded, for this guild, and for good
-- once a guild purge deleted its hides (migration 0516). It compares the digest with
-- its own saved choices and, on a match, vouches for that list to the bot.
CREATE OR REPLACE VIEW web_v1.leaderboard_visibility
WITH (security_barrier = true) AS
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
JOIN web_contract_meta meta ON meta.singleton;

-- Monotonic hide revision fence (requires cutover migration 0521). Separate
-- view so earlier migrations that replace leaderboard_visibility keep its
-- four-column shape.
CREATE OR REPLACE VIEW web_v1.leaderboard_hide_revision
WITH (security_barrier = true) AS
SELECT rev.revision AS hides_revision
FROM leaderboard_hide_revision rev
WHERE rev.singleton;

UPDATE web_contract_meta SET contract_version = '1.4'
 WHERE singleton AND contract_version = '1.3';
