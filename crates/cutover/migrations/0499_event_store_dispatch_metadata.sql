-- rollback-compatible: nullable metadata leaves prior writers and restores valid.
SET LOCAL lock_timeout = '5s';
ALTER TABLE event_store ADD COLUMN dispatch_metadata JSONB;
