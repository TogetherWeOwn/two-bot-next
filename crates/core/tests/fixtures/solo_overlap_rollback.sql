-- The attempted cross-day flush can write on day one before day two refuses it.
DO $$
BEGIN
  ASSERT (SELECT count(*) = 1 AND bool_and(eligible_solo_seconds = 300 AND solo_xp_awarded = 10)
          FROM voice_seeding_daily WHERE guild_id = '1545644954272137297' AND member_id = '100000000000000002');
  ASSERT EXISTS (SELECT FROM member_levels
                 WHERE guild_id = '1545644954272137297' AND member_id = '100000000000000002'
                   AND xp = 10 AND voice_xp = 10);
  ASSERT (SELECT count(*) = 1 AND sum(seasonal_xp) = 10 FROM member_season_xp
          WHERE guild_id = '1545644954272137297' AND member_id = '100000000000000002');
  ASSERT (SELECT count(*) = 1 AND bool_and(source = 'voice_solo' AND xp = 10) FROM xp_awards
          WHERE guild_id = '1545644954272137297' AND member_id = '100000000000000002');
  ASSERT NOT EXISTS (SELECT FROM member_voice_seeding_stats
                     WHERE guild_id = '1545644954272137297' AND member_id = '100000000000000002');
END;
$$;
