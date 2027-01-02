-- Expand-only metadata for host-approved LFG group openings (#3955).
--
-- Existing posts and rows written by older releases stay unlisted by default
-- (game_data_id NULL, platform NULL, public_listing FALSE, listing_approved_at NULL).
-- Game ID, platform, and public listing approval are never inferred from titles.
-- Rollback: older releases ignore these columns and continue inserting/updating
-- rows normally, leaving new rows unlisted.
SET LOCAL lock_timeout = '5s';

ALTER TABLE IF EXISTS lfg_posts
    ADD COLUMN IF NOT EXISTS game_data_id TEXT,
    ADD COLUMN IF NOT EXISTS platform TEXT,
    ADD COLUMN IF NOT EXISTS public_listing BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN IF NOT EXISTS listing_approved_at TIMESTAMPTZ;

ALTER TABLE IF EXISTS lfg_posts
    ADD CONSTRAINT lfg_posts_game_data_id_nonempty
        CHECK (game_data_id IS NULL OR length(btrim(game_data_id)) > 0) NOT VALID,
    ADD CONSTRAINT lfg_posts_platform_slug
        CHECK (platform IS NULL OR platform ~ '^[a-z0-9][a-z0-9_-]{0,31}$') NOT VALID,
    ADD CONSTRAINT lfg_posts_public_listing_requires_approval
        CHECK (
            NOT public_listing
            OR (
                game_data_id IS NOT NULL
                AND platform IS NOT NULL
                AND listing_approved_at IS NOT NULL
            )
        ) NOT VALID;
