-- The website shows Prospect and Member only. Stored rows of the retired ranks stay.
--
-- sql/web_v1.sql holds the views, but no deploy runs that file on an existing
-- database. This replaces the three changed views where they exist. CREATE OR
-- REPLACE keeps each view's owner, grants and columns, and it is refused when
-- two_bot_migrator does not own the view. A database without the views gets the
-- same definitions from sql/web_v1.sql.
SET LOCAL lock_timeout = '5s';
DO $migration$
DECLARE
    -- The schema name apply_web_contract uses for the same tables.
    web text := CASE current_schema() WHEN 'public' THEN 'web_v1' ELSE current_schema() || '_web_v1' END;
    view_name text;
    definition text;
BEGIN
    FOR view_name, definition IN VALUES
('rank_counts', $view$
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
WHERE l.rank_key IN ('prospect', 'member')
ORDER BY l.rank_order
$view$),
('rank_ladder', $view$
SELECT rank_key, role_id FROM rank_ladder
WHERE rank_key IN ('prospect', 'member')
$view$),
('members', $view$
SELECT
  m.member_id,
  web_v1._iso(m.joined_at) AS joined_at,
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
  )
$view$)
    LOOP
        IF EXISTS (SELECT FROM pg_catalog.pg_class c
                   JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                   WHERE n.nspname = web AND c.relname = view_name) THEN
            EXECUTE format('CREATE OR REPLACE VIEW %I.%I AS ', web, view_name)
                || replace(definition, 'web_v1', quote_ident(web));
        END IF;
    END LOOP;
END
$migration$;
