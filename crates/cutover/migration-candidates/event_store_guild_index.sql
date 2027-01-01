-- no-transaction
CREATE INDEX CONCURRENTLY idx_event_store_guild_id ON event_store (guild_id);
