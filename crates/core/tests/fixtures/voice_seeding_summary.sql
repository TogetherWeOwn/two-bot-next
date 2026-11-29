UPDATE web_contract_meta SET guild_id = '1' WHERE singleton;
INSERT INTO lobby_beacons
  (id, guild_id, voice_channel_id, text_channel_id, message_id, starter_id, status, closed_at,
   created_at, updated_at)
VALUES ('1', '1', '11', '21', '31', '101', 'open', NULL,
        now() - interval '1 hour', '2026-08-02T10:00:00Z'),
       ('2', '1', '12', '21', '32', '102', 'closed', now(),
        now() - interval '1 hour', '2026-08-02T12:00:00Z'),
       ('3', '2', '13', '21', '33', '101', 'open', NULL,
        now() - interval '1 hour', '2026-08-02T13:00:00Z');
INSERT INTO voice_spark_events
  (idempotency_key, guild_id, season_id, channel_id, starter_id, joiner_id, pair_low_id,
   pair_high_id, solo_wait_seconds, overlap_seconds, starter_xp, joiner_xp, occurred_at,
   recorded_at)
SELECT key, guild_id, '2026-Q3', '11', '101', '102', '101', '102', 120, 300, 75, 50,
       now() + age, '2026-08-02T11:00:00Z'
FROM (VALUES ('fresh', '1', interval '-29 days'), ('old', '1', interval '-31 days'),
             ('future', '1', interval '1 day'), ('other', '2', interval '-1 day')
) AS events(key, guild_id, age);
