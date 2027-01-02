-- Records that a gateway has run on this database since it was restored or
-- imported into. Holds no server or member identity. Restore and rollback
-- import clear it; session clearing and member erasure leave it alone.
-- Rollback: older builds ignore this table; restore and import still reset
-- gateway_sessions.verified_checkpoint as before.
CREATE TABLE IF NOT EXISTS gateway_starts (
    singleton BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
    started_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp()
);

-- The bot needs this table as soon as it exists, and the role plan is not part
-- of a deploy. The read-only role gets SELECT so repeat-privacy can read the
-- previous database with read-only credentials.
DO $runtime_grants$
BEGIN
    IF EXISTS (SELECT FROM pg_roles WHERE rolname = 'two_bot_runtime') THEN
        GRANT SELECT, INSERT, UPDATE, DELETE ON gateway_starts TO two_bot_runtime;
    END IF;
    IF EXISTS (SELECT FROM pg_roles WHERE rolname = 'two_bot_migrator_ro') THEN
        GRANT SELECT ON gateway_starts TO two_bot_migrator_ro;
    END IF;
END
$runtime_grants$;
