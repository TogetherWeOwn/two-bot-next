-- A replay in a second guild is independent. There are two credited days
-- separated by a gap, with a distinct accounting row for each of the joiners.
DO $$
BEGIN
  ASSERT (SELECT count(*) = 4 FROM voice_seeding_daily WHERE guild_id = '1545644954272137298');
  ASSERT (SELECT count(*) = 2 FROM voice_seeding_daily
          WHERE guild_id = '1545644954272137298' AND member_id = '100000000000000002'
            AND sparks_started = 1 AND sparks_joined = 0 AND qualified_starter_day);
  ASSERT (SELECT count(*) = 2 FROM voice_seeding_daily
          WHERE guild_id = '1545644954272137298' AND member_id IN ('100000000000000001', '100000000000000003')
            AND sparks_started = 0 AND sparks_joined = 1 AND NOT qualified_starter_day);
  ASSERT EXISTS (SELECT FROM member_voice_seeding_stats
                 WHERE guild_id = '1545644954272137298' AND member_id = '100000000000000002'
                   AND rooms_sparked_lifetime = 2 AND sparks_joined_lifetime = 0
                   AND current_streak_days = 1 AND best_streak_days = 1);
  ASSERT (SELECT count(*) = 2 FROM member_voice_seeding_stats
          WHERE guild_id = '1545644954272137298' AND member_id IN ('100000000000000001', '100000000000000003')
            AND rooms_sparked_lifetime = 0 AND sparks_joined_lifetime = 1 AND last_qualified_day IS NULL);
END;
$$;

-- Simulate an earlier lifetime streak whose detail is no longer available.
UPDATE member_voice_seeding_stats SET best_streak_days = 9
WHERE guild_id = '1545644954272137298' AND member_id = '100000000000000002';

-- Pin the decay watermark even if the two qualified days straddle a season.
UPDATE member_season_xp SET decayed_weeks = 1,
  updated_at = (SELECT max(utc_day) + interval '6 hours' FROM voice_seeding_daily
                WHERE guild_id = '1545644954272137298' AND member_id = '100000000000000002')
WHERE guild_id = '1545644954272137298' AND member_id = '100000000000000002';
