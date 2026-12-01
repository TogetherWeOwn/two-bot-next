-- Synthetic age and enforcement-guard fixtures.
CREATE TEMP TABLE retention_safety_ages AS
SELECT g, now() - make_interval(months => months) AS ts
FROM (VALUES ('expired', 37), ('retained', 35), ('guarded', 37)) AS ages(g, months);

INSERT INTO join_risk_flags (event_id, guild_id, member_id, account_created_at, joined_at, source, score, reasons_json, bulk_join_window, flagged, created_at)
SELECT g, g, '123', ts::text, ts::text, 'fixture', 0, '[]', FALSE, FALSE, ts::text
FROM retention_safety_ages;

INSERT INTO containment_events (audit_entry_id, guild_id, action, weight, occurred_at, state, reason, created_at)
SELECT g, g, 'fixture', 1, ts::text, 'observe', 'test', ts::text
FROM retention_safety_ages;

INSERT INTO containment_incidents (id, guild_id, executor_id, trigger_audit_entry_id, heat, state, started_at)
SELECT g, g, '123', g, 1, CASE WHEN g = 'guarded' THEN 'uncertain' ELSE 'contained' END, ts::text
FROM retention_safety_ages;

INSERT INTO moderation_idempotency (guild_id, idempotency_key, action, request_hash, state, claimed_at)
SELECT g, g, 'fixture', 'hash', 'in_flight', ts
FROM retention_safety_ages;

INSERT INTO moderation_audit (request_id, guild_id, actor_id, action, reason, outcome, idempotency_key, metadata_json, created_at)
SELECT g, g, '123', 'fixture', 'reason', 'outcome', CASE WHEN g = 'guarded' THEN g ELSE 'logged' END, '{}', ts
FROM retention_safety_ages;

INSERT INTO moderation_warnings (id, guild_id, user_id, actor_id, reason, request_id, created_at)
SELECT g, g, '123', '456', 'test', g, ts
FROM retention_safety_ages;

INSERT INTO moderation_scheduled_unbans (request_id, guild_id, user_id, execute_at, reason, state, created_at)
SELECT g, g, '123', ts, 'test', CASE WHEN g = 'guarded' THEN 'pending' ELSE 'done' END, ts
FROM retention_safety_ages;

INSERT INTO moderation_member_bans (request_id, guild_id, user_id, state, created_at)
SELECT g, g, '123', 'accepted', ts
FROM retention_safety_ages;

INSERT INTO automod_delivery_claims (guild_id, message_id, delivery_kind, dry_run, request_hash, claimed_at, result_json, matched_author_id, matched_filter)
SELECT g, '123', 'create', FALSE, g, ts, CASE WHEN g = 'guarded' THEN NULL ELSE '{}'::jsonb END, '456', 'mention_spam'
FROM retention_safety_ages;

INSERT INTO automod_processed_messages (guild_id, message_id, user_id, processed_at)
SELECT g, '123', '456', ts::text
FROM retention_safety_ages;

INSERT INTO automod_violations (guild_id, user_id, violation_count, last_filter, last_message_id, updated_at)
SELECT g, '456', 1, 'mention_spam', '123', ts::text
FROM retention_safety_ages;

INSERT INTO voice_vote_kick_audit (guild_id, vote_id, event, room_id, initiator_id, target_id, outcome, occurred_at)
SELECT g, g, 'vote_started', '123', '456', '789', 'started', ts
FROM retention_safety_ages;
