-- Recent website samples share the guild/game key and lifecycle of the
-- existing aggregate. Older rows start with no sample or recent counts.
ALTER TABLE game_activity_guild_aggregates
  ADD COLUMN web_sessions_by_day JSONB NOT NULL DEFAULT '{}',
  ADD COLUMN web_sample_at TIMESTAMPTZ,
  ADD COLUMN web_active_presence INTEGER,
  ADD COLUMN web_active_voice INTEGER,
  ADD CONSTRAINT web_game_activity_cohort CHECK (
    (web_active_presence IS NULL OR web_active_presence >= 3)
    AND (web_active_voice IS NULL OR web_active_voice BETWEEN 3 AND web_active_presence)
    AND (web_active_voice IS NULL OR web_active_presence IS NOT NULL));
