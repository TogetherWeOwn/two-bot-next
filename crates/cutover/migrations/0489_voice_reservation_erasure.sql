-- This write-only erasure operation stores no rows. PostgreSQL checks
-- privileges on relations in a rule action as the rule owner. Runtime keeps
-- its existing admission-table ACL and can erase only settled reservations.
CREATE TABLE voice_create_reservation_deletions (id TEXT PRIMARY KEY);

CREATE RULE erase_settled_voice_reservation AS
ON INSERT TO voice_create_reservation_deletions DO INSTEAD
    DELETE FROM voice_create_reservations
    WHERE id = NEW.id AND settled_at IS NOT NULL RETURNING id;

DO $privacy_grants$
BEGIN
    IF EXISTS (SELECT FROM pg_roles WHERE rolname = 'two_bot_runtime') THEN
        GRANT SELECT, INSERT, UPDATE, DELETE ON voice_create_reservation_deletions TO two_bot_runtime;
    END IF;
    IF EXISTS (SELECT FROM pg_roles WHERE rolname = 'two_bot_migrator_ro') THEN
        GRANT SELECT ON voice_create_reservation_deletions TO two_bot_migrator_ro;
    END IF;
END
$privacy_grants$;
