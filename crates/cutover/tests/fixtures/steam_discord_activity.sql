INSERT INTO event_store (event_type, guild_id, user_id, event_time, dedup_key, presence_status, activity_type)
VALUES
    ('PRESENCE_UPDATE', '1545644954272137297', '123456789012345678', now() - interval '1 hour', 'presence:live', 'online', 0),
    ('PRESENCE_UPDATE', '1545644954272137297', '123456789012345678', now() - interval '2 hours', 'presence:repeat', 'idle', NULL),
    ('PRESENCE_UPDATE', '1545644954272137297', '123456789012345679', now() - interval '15 days', 'presence:old', 'online', 0),
    ('PRESENCE_UPDATE', '1545644954272137298', '123456789012345679', now(), 'presence:other-guild', 'online', 0);

INSERT INTO events (event_type, guild_id, member_id, occurred_at, source, metadata, idempotency_key)
VALUES
    ('voice_session_end', '1545644954272137297', '123456789012345678', now(), 'fixture',
     '{"startKnown":true,"durationSeconds":120}', 'voice:live'),
    ('voice_session_ended', '1545644954272137297', '123456789012345679', now(), 'fixture',
     '{bad json', 'voice:invalid'),
    ('voice_session_end', '1545644954272137297', '123456789012345679', now(), 'fixture',
     '{"startKnown":false,"durationSeconds":100}', 'voice:unknown-start');
