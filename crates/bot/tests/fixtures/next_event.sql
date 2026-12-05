INSERT INTO scheduled_events (guild_id, event_id, name, starts_at, status, updated_at)
SELECT $1, id::text, 'mirror title', $3, 'scheduled', $3
FROM generate_series($2::bigint, $2::bigint + 5) AS id
UNION ALL VALUES
    ('2222', ($2 - 3)::text, 'foreign', $3, 'scheduled', $3),
    ($1, ($2 - 2)::text, 'past', '2000-01-01T00:00:00.000Z', 'scheduled', $3),
    ($1, ($2 - 1)::text, 'cancelled', $3, 'cancelled', $3)
