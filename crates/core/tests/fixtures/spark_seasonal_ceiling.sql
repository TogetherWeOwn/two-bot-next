-- The joiner can receive lifetime XP but cannot receive seasonal XP.
INSERT INTO member_season_xp (guild_id, member_id, season_id, seasonal_xp, updated_at)
VALUES ('1545644954272137297', '100000000000000002', $1, 9007199254740991, '2026-01-01 00:00:00+00');
