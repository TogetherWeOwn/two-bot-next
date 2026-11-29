DO $$
BEGIN
  ASSERT (SELECT count(*) = 1 FROM member_season_xp);
  ASSERT EXISTS (SELECT FROM member_season_xp
                 WHERE guild_id = '1545644954272137297' AND member_id = '100000000000000002'
                   AND seasonal_xp = 9007199254740991 AND updated_at = '2026-01-01 00:00:00+00');
  ASSERT NOT EXISTS (SELECT FROM member_levels UNION ALL SELECT FROM voice_spark_events
                     UNION ALL SELECT FROM voice_seeding_daily UNION ALL SELECT FROM member_voice_seeding_stats
                     UNION ALL SELECT FROM xp_awards);
END;
$$;

DELETE FROM member_season_xp;
