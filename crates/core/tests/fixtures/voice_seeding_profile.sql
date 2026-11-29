INSERT INTO members (guild_id, member_id) VALUES
  ('1', '101'), ('1', '102'), ('1', '103'), ('1', '104');
INSERT INTO voice_seeding_daily
  (guild_id, member_id, utc_day, season_id, eligible_solo_seconds, sparks_started,
   qualified_starter_day, updated_at)
SELECT '1', '101', date '2020-06-01' + n, '2020-Q2', 0, 1, true,
       timestamptz '2020-06-10T00:00:00Z'
FROM generate_series(1, 10) AS n
UNION ALL
SELECT '1', '102', date '2020-06-01' + n, '2020-Q2', 900, 0, true, '2020-06-10T00:00:00Z'
FROM generate_series(1, 5) AS n
UNION ALL
SELECT '1', '103', date '2020-06-01' + n, '2020-Q2', 0, least(3, 25 - 3 * n), true,
       '2020-06-10T00:00:00Z'
FROM generate_series(0, 8) AS n;
INSERT INTO voice_seeding_daily
  (guild_id, member_id, utc_day, season_id, sparks_started, qualified_starter_day)
VALUES ('1', '101', '2020-07-07', '2020-Q3', 2, true);
INSERT INTO member_voice_seeding_stats
  (guild_id, member_id, rooms_sparked_lifetime, sparks_joined_lifetime,
   current_streak_days, best_streak_days, last_qualified_day, updated_at)
VALUES ('1', '101', 15, 3, 2, 10, '2020-07-07', '2020-07-07T00:00:00Z'),
       ('1', '102', 0, 0, 5, 5, (now() AT TIME ZONE 'UTC')::date - 1, now());
INSERT INTO member_badges (guild_id, member_id, badge_key, granted_at, source_window)
VALUES ('1', '101', 'founding_regular', '2020-06-01T00:00:00Z', 'launch'),
       ('1', '104', 'founding_regular', '2020-06-01T00:00:00Z', 'launch');
