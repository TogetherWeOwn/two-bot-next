-- Synthetic aggregate inputs for the webhook database test.
INSERT INTO internal_event_keys (guild_id, event_id, event_key)
VALUES ('100000000000000001', '200000000000000001', 'fixture');

INSERT INTO event_instance_windows (guild_id, event_id, instance_starts_at, starts_at, ends_at, status, observed_at)
VALUES ('100000000000000001', '200000000000000001', '2026-01-01 00:00Z',
        now() - interval '1 hour', now() - interval '30 minutes',
        'completed', '2026-01-01T00:00:00.000Z');

INSERT INTO event_attendance_windows (guild_id, event_id, event_key, instance_starts_at, starts_at, ends_at)
SELECT guild_id, event_id, 'fixture', instance_starts_at, starts_at, ends_at
FROM event_instance_windows;

INSERT INTO privacy_opt_outs (guild_id, member_id) VALUES ('100000000000000001', '3');

INSERT INTO event_rsvps (guild_id, event_id, user_id, status, responded_at)
VALUES ('100000000000000001', '200000000000000001', '1', 'going', now()),
       ('100000000000000001', '200000000000000001', '3', 'declined', now()),
       ('100000000000000002', '200000000000000001', '2', 'interested', now());

INSERT INTO event_voice_sessions (guild_id, member_id, channel_id, joined_at, event_keys)
SELECT '100000000000000001', member_id, room, now() - offset_time,
       ARRAY['fixture/200000000000000001/1767225600000000']
FROM (VALUES ('1', '10', interval '50 minutes'), ('2', '10', interval '50 minutes'),
             ('3', '10', interval '50 minutes'), ('4', '11', interval '50 minutes'),
             ('5', '10', interval '25 minutes')) AS members(member_id, room, offset_time);

INSERT INTO voice_spark_events (guild_id, idempotency_key, season_id, channel_id,
    starter_id, joiner_id, pair_low_id, pair_high_id, solo_wait_seconds, overlap_seconds,
    starter_xp, joiner_xp, occurred_at)
SELECT '100000000000000001', 'fixture-spark-' || member_id, 'fixture', '10', '1', member_id, '1', member_id,
       120, 300, 0, 0, now() - interval '40 minutes'
FROM (VALUES ('2'), ('3'), ('4')) AS peers(member_id);
