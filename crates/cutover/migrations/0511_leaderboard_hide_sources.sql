-- One row per member and source, so clearing one hide never clears another.
-- Any row hides the member. Existing rows came from Discord commands, and the
-- previous release keeps writing without a source, so 'discord' is the default.
ALTER TABLE member_leaderboard_opt_outs
    ADD COLUMN source TEXT NOT NULL DEFAULT 'discord'
        CHECK (source IN ('discord', 'web', 'support'));
ALTER TABLE member_leaderboard_opt_outs DROP CONSTRAINT member_leaderboard_opt_outs_pkey;
ALTER TABLE member_leaderboard_opt_outs
    ADD CONSTRAINT member_leaderboard_opt_outs_pkey PRIMARY KEY (guild_id, member_id, source);

-- When the website last sent its full set of hides. NULL or old means unknown,
-- and the Discord boards withhold results.
ALTER TABLE web_contract_meta ADD COLUMN web_hides_synced_at TIMESTAMPTZ;
