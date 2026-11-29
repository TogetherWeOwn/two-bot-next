-- A late Spark fills the missing day and keeps the longer lifetime best.
DO $$
BEGIN
  ASSERT EXISTS (SELECT FROM member_voice_seeding_stats
                 WHERE guild_id = '1545644954272137298' AND member_id = '100000000000000002'
                   AND rooms_sparked_lifetime = 3 AND current_streak_days = 3 AND best_streak_days = 9);
  ASSERT (SELECT bool_and(decayed_weeks = 1 AND updated_at = (
            SELECT max(utc_day) + interval '6 hours' FROM voice_seeding_daily
            WHERE guild_id = '1545644954272137298' AND member_id = '100000000000000002'
          )) FROM member_season_xp
          WHERE guild_id = '1545644954272137298' AND member_id = '100000000000000002');
END;
$$;
