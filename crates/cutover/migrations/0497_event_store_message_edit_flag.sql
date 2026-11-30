-- The lifecycle writer records whether Discord supplied an edit timestamp.
-- NULL preserves compatibility with previous writers and non-message events.
ALTER TABLE event_store ADD COLUMN IF NOT EXISTS message_edited boolean;
