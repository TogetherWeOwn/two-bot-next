-- rollback-compatible: Additive singleton revision counter and view. Earlier releases ignore this table and view; deferred triggers still advance revision on every hide change, including through the legacy member_leaderboard_opt_outs view.
-- Monotonic revision fence for cross-database leaderboard hide consistency.
-- Both services read this counter before and after building a board or rank
-- across databases and retry (or withhold) whenever it changes. Triggers are
-- DEFERRABLE INITIALLY DEFERRED so the singleton row is updated only at commit
-- time as a leaf lock, avoiding lock-order deadlocks with web_contract_meta.
SET LOCAL lock_timeout = '5s';

CREATE TABLE IF NOT EXISTS leaderboard_hide_revision (
    singleton BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
    revision BIGINT NOT NULL DEFAULT 0
);
INSERT INTO leaderboard_hide_revision (singleton, revision) VALUES (TRUE, 0)
ON CONFLICT (singleton) DO NOTHING;

DO $runtime_grants$
BEGIN
    IF EXISTS (SELECT FROM pg_roles WHERE rolname = 'two_bot_runtime') THEN
        GRANT SELECT, INSERT, UPDATE, DELETE ON leaderboard_hide_revision TO two_bot_runtime;
    END IF;
    IF EXISTS (SELECT FROM pg_roles WHERE rolname = 'two_bot_migrator_ro') THEN
        GRANT SELECT ON leaderboard_hide_revision TO two_bot_migrator_ro;
    END IF;
END
$runtime_grants$;

CREATE FUNCTION leaderboard_hides_advance_revision() RETURNS trigger
LANGUAGE plpgsql VOLATILE SET search_path = pg_catalog, pg_temp AS $$
DECLARE
    affected BIGINT;
BEGIN
    EXECUTE pg_catalog.format(
        'UPDATE %I.leaderboard_hide_revision SET revision = revision + 1 WHERE singleton = TRUE',
        TG_TABLE_SCHEMA
    );
    GET DIAGNOSTICS affected = ROW_COUNT;
    IF affected <> 1 THEN
        RAISE EXCEPTION 'leaderboard_hide_revision row is missing';
    END IF;
    RETURN NULL;
END;
$$;

REVOKE ALL ON FUNCTION leaderboard_hides_advance_revision() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER trg_leaderboard_hides_rev
AFTER INSERT OR UPDATE OR DELETE ON leaderboard_hides
DEFERRABLE INITIALLY DEFERRED
FOR EACH ROW EXECUTE FUNCTION leaderboard_hides_advance_revision();

CREATE CONSTRAINT TRIGGER trg_privacy_opt_outs_hide_rev
AFTER INSERT OR UPDATE OR DELETE ON privacy_opt_outs
DEFERRABLE INITIALLY DEFERRED
FOR EACH ROW EXECUTE FUNCTION leaderboard_hides_advance_revision();

CREATE CONSTRAINT TRIGGER trg_member_exclusions_hide_rev
AFTER INSERT OR UPDATE OR DELETE ON member_exclusions
DEFERRABLE INITIALLY DEFERRED
FOR EACH ROW EXECUTE FUNCTION leaderboard_hides_advance_revision();

CREATE CONSTRAINT TRIGGER trg_web_contract_meta_hide_rev
AFTER INSERT OR UPDATE OR DELETE ON web_contract_meta
DEFERRABLE INITIALLY DEFERRED
FOR EACH ROW EXECUTE FUNCTION leaderboard_hides_advance_revision();

DO $migration$
DECLARE
    web text := CASE current_schema() WHEN 'public' THEN 'web_v1' ELSE current_schema() || '_web_v1' END;
    definition text := $view$
SELECT rev.revision AS hides_revision
FROM leaderboard_hide_revision rev
WHERE rev.singleton
$view$;
BEGIN
    IF EXISTS (SELECT FROM pg_catalog.pg_namespace WHERE nspname = web) THEN
        EXECUTE format('CREATE OR REPLACE VIEW %I.leaderboard_hide_revision WITH (security_barrier = true) AS ', web)
            || definition;
        IF EXISTS (SELECT FROM pg_roles WHERE rolname = 'two_web_reader') THEN
            EXECUTE format('GRANT SELECT ON %I.leaderboard_hide_revision TO two_web_reader', web);
        END IF;
    END IF;
END
$migration$;
