-- Discord permission masks on projected role and channel-overwrite snapshots.
ALTER TABLE event_store ADD COLUMN IF NOT EXISTS permission_allow text,
    ADD COLUMN IF NOT EXISTS permission_deny text;
