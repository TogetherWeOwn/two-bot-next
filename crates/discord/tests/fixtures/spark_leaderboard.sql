INSERT INTO member_voice_seeding_stats
    (guild_id, member_id, rooms_sparked_lifetime, current_streak_days, best_streak_days, last_qualified_day)
VALUES ('1545644954272137297', '100000000000000001', 3, 2, 2, '2026-11-28');

INSERT INTO voice_seeding_daily
    (guild_id, member_id, utc_day, season_id, sparks_started, qualified_starter_day)
VALUES ('1545644954272137297', '100000000000000001', '2026-11-28', '2026-Q4', 2, true),
       ('1545644954272137297', '100000000000000001', '2026-09-28', '2026-Q3', 1, true);

INSERT INTO member_badges (guild_id, member_id, badge_key, source_window)
VALUES ('1545644954272137297', '100000000000000001', 'founding_regular', 'fixture');
