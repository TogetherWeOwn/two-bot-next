-- no-transaction
-- Run as a standalone statement before capture activation. SQLx's migration
-- lock can deadlock with concurrent builds waiting on another migrator's
-- snapshot. Check pg_index.indisvalid before retrying an interrupted build.
CREATE INDEX CONCURRENTLY idx_event_store_member_ids
    ON event_store USING gin ((ARRAY[actor_id, target_id, user_id, inviter_id]));
