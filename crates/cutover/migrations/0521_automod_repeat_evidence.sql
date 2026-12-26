-- How many milliseconds before a repeated message its identical earlier copies came.
-- A later look at a stored match needs them, because the repeat settings may have
-- changed since and the history in memory ends with the process. Numbers only, at most
-- 20 of them. Older builds ignore the column, and their rows have NULL here.
SET LOCAL lock_timeout = '5s';
ALTER TABLE automod_delivery_claims ADD COLUMN matched_earlier_copies_ms BIGINT[];
