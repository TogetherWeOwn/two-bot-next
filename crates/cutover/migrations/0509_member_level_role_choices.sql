-- Level reward roles follow each member's own choice. With no row a member
-- has not chosen: they get no level role and keep any role they already have.
-- opted_in = true means grant the earned rungs; false means they withdrew and
-- hold no ladder role. Additive only. Rollback: a previous image ignores this
-- table; DROP TABLE member_level_role_choices once no release reads it.
CREATE TABLE member_level_role_choices (
    guild_id TEXT NOT NULL,
    member_id TEXT NOT NULL,
    opted_in BOOLEAN NOT NULL,
    chosen_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (guild_id, member_id)
);
