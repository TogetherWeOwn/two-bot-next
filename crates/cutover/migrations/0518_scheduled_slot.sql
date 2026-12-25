-- A claim overwrites next_run_at with its lease, and a retry with its delay. Keep the time the
-- running occurrence was scheduled for, so a late run cannot move every later post (#3543).
-- Nullable and unused by older releases. A row without it takes next_run_at at its next claim.
ALTER TABLE scheduled_messages ADD COLUMN IF NOT EXISTS slot_at TEXT;
