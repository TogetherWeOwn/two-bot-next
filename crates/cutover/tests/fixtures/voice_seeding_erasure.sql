-- Same subject across guilds plus a different member in the requested guild.
INSERT INTO voice_seeding_daily (guild_id, member_id, utc_day, season_id)
VALUES ('1545644954272137297', '123456789012345678', DATE '2026-11-28', '2026-Q4'),
       ('1545644954272137297', '123456789012345679', DATE '2026-11-28', '2026-Q4'),
       ('1545644954272137298', '123456789012345678', DATE '2026-11-28', '2026-Q4');

INSERT INTO member_voice_seeding_stats (guild_id, member_id, rooms_sparked_lifetime)
SELECT guild_id, member_id, 2 FROM voice_seeding_daily;

INSERT INTO member_badges (guild_id, member_id, badge_key, source_window)
SELECT guild_id, member_id, 'founding_regular', 'fixture' FROM voice_seeding_daily;

INSERT INTO member_beacon_opt_outs (guild_id, member_id)
SELECT guild_id, member_id FROM voice_seeding_daily;

INSERT INTO member_leaderboard_opt_outs (guild_id, member_id)
SELECT guild_id, member_id FROM voice_seeding_daily;

INSERT INTO member_level_role_choices (guild_id, member_id, opted_in)
SELECT guild_id, member_id, true FROM voice_seeding_daily;

INSERT INTO voice_spark_events
    (guild_id, starter_id, joiner_id, pair_low_id, pair_high_id, idempotency_key,
     season_id, channel_id, solo_wait_seconds, overlap_seconds, starter_xp, joiner_xp, occurred_at)
SELECT guild, starter, joiner, LEAST(starter, joiner), GREATEST(starter, joiner), key,
       '2026-Q4', '101', 120, 300, 75, 50, now() - make_interval(hours => age)
FROM (VALUES
    ('1545644954272137297', '123456789012345678', '123456789012345679', 'subject-starter', 2159),
    ('1545644954272137297', '123456789012345679', '123456789012345678', 'subject-joiner', 0),
    ('1545644954272137297', '123456789012345679', '123456789012345680', 'unrelated', 0),
    -- An imported key can identify a subject even if the role columns do not.
    ('1545644954272137297', '123456789012345679', '123456789012345680', 'imported:legacy:1545644954272137297:101:123456789012345678:123456789012345680:1000', 0),
    ('1545644954272137298', '123456789012345679', '123456789012345678', 'foreign', 0),
    ('1545644954272137297', '123456789012345678', '123456789012345679', 'expired', 2161)
) AS rows(guild, starter, joiner, key, age);

INSERT INTO lobby_beacons
    (id, guild_id, starter_id, voice_channel_id, text_channel_id, message_id, status, created_at, closed_at)
SELECT id, guild, starter, id, '102', id, status, now() - interval '91 days',
       CASE WHEN status = 'closed' THEN now() - make_interval(hours => age) END
FROM (VALUES
    ('subject', '1545644954272137297', '123456789012345678', 'open', 0),
    ('unrelated', '1545644954272137297', '123456789012345679', 'closed', 2159),
    ('foreign', '1545644954272137298', '123456789012345678', 'open', 0),
    ('expired', '1545644954272137297', '123456789012345678', 'closed', 2161)
) AS rows(id, guild, starter, status, age);
