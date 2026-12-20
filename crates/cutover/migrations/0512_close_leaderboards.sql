-- Closes the Discord leaderboards on every bot version that cannot hide a member
-- who chose it on the website only. Those are all versions before migration 0511.
--
-- The website's boards show the opposite group, so scripts/close-leaderboards.sh
-- applies this together with sql/close_web_leaderboards.sql, or neither.
--
-- A change to the bot would end with a rollback. This sits in the database, so it
-- also holds for the version that is live now, after a restart and after a rollback.
--
-- Only their boards and /rank name member_leaderboard_opt_outs and a ranking table in
-- one statement. The policy refuses that statement and the bot answers "unavailable".
-- Everything else passes as before: /privacy, XP, rewards, decay, erasure and backups.
-- 0511 takes the old table name away, so this never matches a version after it.
--
-- The website's older Sparks board reads web_v1.voice_seeding_leaderboard. Until 0511
-- that view does not know every hide either, so its rows are refused too.
--
-- It is on the ranking tables because a policy runs only for rows it reads: on the
-- list of hides it would not run while that list is empty.
-- two_bot_migrator_ro only writes reports, and those must read every row.
-- Row security does not bind a SUPERUSER or BYPASSRLS login. FORCE binds the owner.
SET LOCAL lock_timeout = '5s';
CREATE POLICY leaderboards_closed ON member_levels
    USING ((SELECT CASE WHEN current_user <> 'two_bot_migrator_ro'
            AND current_query() LIKE '%member_leaderboard_opt_outs%'
        THEN concat('leaderboards are closed until migration 0511')::boolean ELSE true END))
    WITH CHECK (true);
ALTER TABLE member_levels ENABLE ROW LEVEL SECURITY, FORCE ROW LEVEL SECURITY;
CREATE POLICY leaderboards_closed ON member_season_xp
    USING ((SELECT CASE WHEN current_user <> 'two_bot_migrator_ro'
            AND current_query() LIKE '%member_leaderboard_opt_outs%'
        THEN concat('leaderboards are closed until migration 0511')::boolean ELSE true END))
    WITH CHECK (true);
ALTER TABLE member_season_xp ENABLE ROW LEVEL SECURITY, FORCE ROW LEVEL SECURITY;
CREATE POLICY leaderboards_closed ON voice_seeding_daily
    USING ((SELECT CASE WHEN current_user <> 'two_bot_migrator_ro'
            AND (current_query() LIKE '%member_leaderboard_opt_outs%'
                OR (current_query() LIKE '%voice_seeding_leaderboard%'
                    AND EXISTS (SELECT FROM pg_class WHERE relname = 'member_leaderboard_opt_outs')))
        THEN concat('leaderboards are closed until migration 0511')::boolean ELSE true END))
    WITH CHECK (true);
ALTER TABLE voice_seeding_daily ENABLE ROW LEVEL SECURITY, FORCE ROW LEVEL SECURITY;
