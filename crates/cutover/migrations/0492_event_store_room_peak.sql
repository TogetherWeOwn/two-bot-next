-- Nullable numeric sample. Older writers omit it and older readers can ignore it.
ALTER TABLE event_store ADD COLUMN room_peak_size integer;
