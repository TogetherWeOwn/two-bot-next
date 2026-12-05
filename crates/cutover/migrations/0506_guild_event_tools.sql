CREATE TABLE guild_event_tools (
    guild_id TEXT PRIMARY KEY,
    templates JSONB NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(templates) = 'object'),
    lead_minutes SMALLINT NOT NULL DEFAULT 15 CHECK (lead_minutes BETWEEN 5 AND 120),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
