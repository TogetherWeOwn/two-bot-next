-- no-transaction
-- The oldest eligible range now includes every capture family.
CREATE INDEX CONCURRENTLY idx_event_store_expiry_event_time_id ON event_store (event_time, id);
