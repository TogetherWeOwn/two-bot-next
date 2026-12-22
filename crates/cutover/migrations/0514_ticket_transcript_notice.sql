-- The retention period this ticket's opening notice stated. NULL means no
-- release recorded one. Every notice posted before this column said 90 days.
-- rollback-compatible: earlier releases neither read nor write it.
SET LOCAL lock_timeout = '5s';
ALTER TABLE tickets
  ADD COLUMN transcript_notice TEXT,
  ADD CONSTRAINT tickets_transcript_notice_check
    CHECK (transcript_notice IN ('90 days', '2 years')) NOT VALID;
