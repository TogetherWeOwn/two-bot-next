-- Synthetic per-cohort fixtures installed only in the disposable test database.
CREATE FUNCTION seed_retention_v12(g text, delta integer, as_of timestamptz)
RETURNS void LANGUAGE SQL AS $$
INSERT INTO presence_probe (guild_id, observed_at, approximate_presence_count)
SELECT g, to_char(t AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"'), 1 FROM (SELECT as_of - make_interval(days => 30 + delta) AS t) AS age;

INSERT INTO events (guild_id, occurred_at, event_type, member_id, source, metadata, idempotency_key)
SELECT g, t, 'voice_session_start', '1', 'fixture', '{}', g FROM (SELECT as_of - make_interval(days => 30 + delta) AS t) AS age;

INSERT INTO operational_audit_log (guild_id, occurred_at, created_at, entry_id, event_kind, metadata_json)
SELECT g, t, t, g, 'moderation_action', '{}' FROM (SELECT as_of - make_interval(days => 45 + delta) AS t) AS age;

INSERT INTO event_voice_sessions (guild_id, joined_at, member_id, channel_id)
SELECT g, t, '1', '2' FROM (SELECT as_of - make_interval(days => 90 + delta) AS t) AS age;

INSERT INTO voice_spark_events (guild_id, occurred_at, idempotency_key, season_id, channel_id, starter_id, joiner_id, pair_low_id, pair_high_id, solo_wait_seconds, overlap_seconds, starter_xp, joiner_xp)
SELECT g, t, g, 'season', '1', '2', '3', '2', '3', 120, 300, 1, 1 FROM (SELECT as_of - make_interval(days => 90 + delta) AS t) AS age;

INSERT INTO lobby_beacons (guild_id, created_at, closed_at, id, status, voice_channel_id, text_channel_id, message_id, starter_id)
SELECT g, t, t, g, 'closed', '1', '2', '3', '4' FROM (SELECT as_of - make_interval(days => 90 + delta) AS t) AS age;

INSERT INTO event_store (guild_id, event_type, dedup_key, event_time)
SELECT g, kind, g || '-' || kind, as_of - make_interval(days => days + delta)
FROM (VALUES
    ('PRESENCE_UPDATE', 30),
    ('VOICE_STATE_UPDATE', 30),
    ('MESSAGE_CREATE', 30),
    ('GUILD_AUDIT_LOG_ENTRY_CREATE', 45),
    ('SNAPSHOT_AUDIT_LOG', 45),
    ('MESSAGE_POLL_VOTE_ADD', 90),
    ('SNAPSHOT_REACTION_USER', 90),
    ('SNAPSHOT_POLL_VOTER', 90)
) AS captures(kind, days);
$$;

INSERT INTO operational_audit_log (guild_id, occurred_at, created_at, entry_id, event_kind, metadata_json)
VALUES ('audit-reconcile', now() - interval '46 days', now(), 'audit-reconcile', 'moderation_action', '{}'),
       ('audit-non-discord', now() - interval '46 days', now(), 'audit-non-discord', 'message_edit', '{}');

-- A malformed legacy value must not abort the active retention transaction.
INSERT INTO presence_probe (guild_id, observed_at, approximate_presence_count)
VALUES ('presence-invalid', 'invalid-date', 1);
