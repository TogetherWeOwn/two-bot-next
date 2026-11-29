-- Failure on the second credit preserves only the pre-existing ceiling row.
DO $$
BEGIN
  ASSERT (SELECT count(*) = 1 FROM member_levels);
  ASSERT EXISTS (SELECT FROM member_levels
                 WHERE guild_id = '1545644954272137297' AND member_id = '100000000000000002'
                   AND xp = 9007199254740991 AND imported_xp = xp AND voice_xp = 0);
  ASSERT NOT EXISTS (SELECT FROM voice_spark_events UNION ALL SELECT FROM voice_seeding_daily
                     UNION ALL SELECT FROM member_voice_seeding_stats UNION ALL SELECT FROM member_season_xp
                     UNION ALL SELECT FROM xp_awards);
END;
$$;

DELETE FROM member_levels;
