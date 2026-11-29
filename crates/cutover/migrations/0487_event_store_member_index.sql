-- no-transaction
-- Index the four member identity positions searched by erasure and opt-out.
CREATE INDEX CONCURRENTLY idx_event_store_member_ids
    ON event_store USING gin ((ARRAY[actor_id, target_id, user_id, inviter_id]));
