-- One row per member and source, so clearing one hide never clears another.
-- Any row hides the member. Existing rows came from Discord commands.
--
-- The rename is the rollback fence, so this deliberately breaks the previous
-- release's leaderboard queries. That release clears every source at once,
-- ignores analytics opt-outs on the XP board and cannot tell when the website's
-- hides are missing. Without the old name it answers "unavailable" instead of
-- showing a hidden member, however it comes back: automatic rollback, a manual
-- one or a merged revert. Never add a table or view under the old name.
-- rollback-safe-drop: member_leaderboard_opt_outs
ALTER TABLE member_leaderboard_opt_outs RENAME TO leaderboard_hides;
ALTER TABLE leaderboard_hides
    ADD COLUMN source TEXT NOT NULL DEFAULT 'discord'
        CHECK (source IN ('discord', 'web', 'support'));
ALTER TABLE leaderboard_hides DROP CONSTRAINT member_leaderboard_opt_outs_pkey;
ALTER TABLE leaderboard_hides
    ADD CONSTRAINT leaderboard_hides_pkey PRIMARY KEY (guild_id, member_id, source);

-- web_hides_synced_at: the read time of the website's last full list of hides.
-- The Discord boards show results only while the website confirms that exact list.
-- support_hides_confirmed_at: when staff confirmed that hides members asked for
-- before this release are recorded. Both services withhold results while NULL.
-- An empty table cannot say whether anyone asked, so nothing sets it by itself.
ALTER TABLE web_contract_meta
    ADD COLUMN web_hides_synced_at TIMESTAMPTZ,
    ADD COLUMN support_hides_confirmed_at TIMESTAMPTZ;
