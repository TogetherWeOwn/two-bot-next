-- The three rank views as the release before migration 0515 defined them.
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
ORDER BY l.rank_order;

CREATE OR REPLACE VIEW web_v1.rank_ladder AS
SELECT rank_key, role_id FROM rank_ladder;

CREATE OR REPLACE VIEW web_v1.members AS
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
  mr.rank_key,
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
