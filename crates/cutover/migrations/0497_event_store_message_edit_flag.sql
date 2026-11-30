-- Nullable edit metadata preserves older writers and non-message events.
ALTER TABLE event_store ADD COLUMN IF NOT EXISTS message_edited boolean,
    ADD COLUMN IF NOT EXISTS message_edited_at timestamptz;
