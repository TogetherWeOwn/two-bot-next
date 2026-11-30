CREATE TABLE event_social_deliveries (
    event_key TEXT PRIMARY KEY CHECK (event_key ~ '^[0-7][0-9A-HJKMNP-TV-Z]{25}$'),
    body TEXT CHECK (octet_length(body) <= 8192),
    next_attempt_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX event_social_pending ON event_social_deliveries (next_attempt_at, event_key)
    WHERE body IS NOT NULL;
