-- One row per member and source, so clearing one hide never clears another.
-- Any row hides the member. Existing rows came from Discord commands.
--
-- This commit closes the older leaderboards of both services at once, with no
-- lock or transaction on the website's database. The previous releases here cannot
-- tell when the website's hides are missing, so their boards lose the table they
-- read. The website's gate reads that name on every request and withholds its
-- older boards once it is not a table. Both hold for every release that comes back:
-- a restart, an automatic or manual rollback, or a merged revert. Never add a
-- table under the old name.
-- rollback-safe-drop: member_leaderboard_opt_outs

-- A runner that disappears between two statements keeps its locks no longer than this.
SET LOCAL lock_timeout = '5s';
SET LOCAL idle_in_transaction_session_timeout = '15s';

ALTER TABLE member_leaderboard_opt_outs RENAME TO leaderboard_hides;
ALTER TABLE leaderboard_hides
    ADD COLUMN source TEXT NOT NULL DEFAULT 'discord'
        CHECK (source IN ('discord', 'web', 'support'));
ALTER TABLE leaderboard_hides DROP CONSTRAINT member_leaderboard_opt_outs_pkey;
CREATE UNIQUE INDEX leaderboard_hides_pkey ON leaderboard_hides (guild_id, member_id, source);
ALTER TABLE leaderboard_hides
    ADD CONSTRAINT leaderboard_hides_pkey PRIMARY KEY USING INDEX leaderboard_hides_pkey;

-- Under the old name, older releases still save, clear and read a member's own
-- Discord choice, with these exact statements. Any other read of it is refused,
-- also by a superuser and while no member hides: the condition runs once, before
-- the first row. Without the view those releases have no table at all.
CREATE VIEW member_leaderboard_opt_outs WITH (security_barrier = true) AS
SELECT guild_id, member_id, opted_out_at FROM leaderboard_hides
WHERE source = 'discord' AND (SELECT CASE WHEN current_query() IN (
    'SELECT EXISTS (SELECT FROM member_leaderboard_opt_outs WHERE guild_id = $1 AND member_id = $2)',
    'DELETE FROM member_leaderboard_opt_outs WHERE guild_id = $1 AND member_id = $2'
) THEN true ELSE concat('this release cannot apply every leaderboard hide')::boolean END);
DO $$
BEGIN
    IF EXISTS (SELECT FROM pg_roles WHERE rolname = 'two_bot_runtime') THEN
        GRANT SELECT, INSERT, DELETE ON member_leaderboard_opt_outs TO two_bot_runtime;
    END IF;
END
$$;

-- web_hides_synced_at: the read time of the website's last full list of hides.
-- The Discord boards show results only while the website confirms that exact list.
-- support_hides_confirmed_at: when staff confirmed that hides members asked for
-- before this release are recorded. Both services withhold results while NULL.
-- An empty table cannot say whether anyone asked, so nothing sets it by itself.
ALTER TABLE web_contract_meta
    ADD COLUMN web_hides_synced_at TIMESTAMPTZ,
    ADD COLUMN support_hides_confirmed_at TIMESTAMPTZ;
