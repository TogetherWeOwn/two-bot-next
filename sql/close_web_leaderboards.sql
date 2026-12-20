-- Runs on the website's database, through scripts/close-leaderboards.sh only, together
-- with this repository's migration 0512. Safe to repeat.
--
-- Closes the events board of every website version that cannot hide a member who chose
-- it in Discord. Only its statements name leaderboard_opt_out and rsvps at once. The
-- version that asks the bot for those members passes them in as a string_to_array list.
-- RSVPs, event pages, erasure and saving a profile pass as before.
--
-- Row security does not bind a SUPERUSER or BYPASSRLS login. FORCE binds the owner.
-- A backup login without BYPASSRLS needs pg_dump --enable-row-security for this table.
SET LOCAL lock_timeout = '5s';
SET LOCAL client_min_messages = warning;
DROP POLICY IF EXISTS leaderboards_closed ON public.rsvps;
CREATE POLICY leaderboards_closed ON public.rsvps
    USING ((SELECT CASE WHEN current_query() LIKE '%leaderboard_opt_out%'
            AND current_query() NOT LIKE '%string_to_array%'
        THEN concat('leaderboards are closed until the website asks the bot who hides')::boolean
        ELSE true END))
    WITH CHECK (true);
ALTER TABLE public.rsvps ENABLE ROW LEVEL SECURITY, FORCE ROW LEVEL SECURITY;
