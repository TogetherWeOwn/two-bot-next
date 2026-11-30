-- rollback-compatible: nullable metadata leaves prior writers and restores valid.
SET LOCAL lock_timeout = '5s';
ALTER TABLE event_store
  ADD COLUMN dispatch_ids NUMERIC(20,0)[],
  ADD COLUMN dispatch_trigger_type SMALLINT,
  ADD COLUMN dispatch_count BIGINT,
  ADD COLUMN dispatch_answer_id BIGINT;
