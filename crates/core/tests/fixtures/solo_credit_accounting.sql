DO $$
BEGIN
  ASSERT EXISTS (SELECT FROM member_levels
                 WHERE guild_id = '1545644954272137297' AND member_id = '100000000000000001'
                   AND xp = 160 AND voice_xp = 160);
  ASSERT (SELECT sum(seasonal_xp) = 160 FROM member_season_xp
          WHERE guild_id = '1545644954272137297' AND member_id = '100000000000000001');
  -- A capped flush adds an audit row without advancing the last paid activity.
  ASSERT (SELECT updated_at FROM member_levels
          WHERE guild_id = '1545644954272137297' AND member_id = '100000000000000001') = (
    SELECT max(occurred_at) FROM xp_awards
    WHERE guild_id = '1545644954272137297' AND member_id = '100000000000000001' AND xp > 0
  );
  ASSERT NOT EXISTS (
    SELECT FROM (
      SELECT guild_id, member_id, to_char(occurred_at AT TIME ZONE 'UTC', 'YYYY-"Q"Q') AS season_id,
             max(occurred_at) AS updated_at
      FROM xp_awards WHERE guild_id = '1545644954272137297' AND member_id = '100000000000000001' AND xp > 0
      GROUP BY guild_id, member_id, season_id
    ) AS expected
    LEFT JOIN member_season_xp AS actual USING (guild_id, member_id, season_id)
    WHERE actual.updated_at IS DISTINCT FROM expected.updated_at OR actual.decayed_weeks IS DISTINCT FROM 1
  );
  ASSERT (SELECT array_agg(xp ORDER BY occurred_at) = ARRAY[40, 120, 0]
            AND array_agg(decision ORDER BY occurred_at) = ARRAY['solo_block', 'solo_block', 'solo_daily_cap']
            AND bool_and(source = 'voice_solo') FROM xp_awards
          WHERE guild_id = '1545644954272137297' AND member_id = '100000000000000001');
END;
$$;
