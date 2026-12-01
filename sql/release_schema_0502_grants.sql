-- Exact new-object privileges for the atomic post-0482 expansion.
-- The migrator owns the new objects. Existing database and schema grants stay in place.
GRANT SELECT, INSERT, UPDATE, DELETE ON
    public.backfill_metadata_daily_counts, public.lobby_beacons, public.member_badges,
    public.member_beacon_opt_outs, public.member_leaderboard_opt_outs, public.member_voice_seeding_stats,
    public.steam_member_erasure_fences, public.steam_member_games, public.steam_member_links,
    public.voice_create_reservation_deletions, public.voice_seeding_daily, public.voice_spark_events
TO two_bot_runtime;
GRANT SELECT, INSERT, UPDATE ON public.event_social_deliveries TO two_bot_runtime;
GRANT SELECT ON
    public.backfill_metadata_daily_counts, public.event_social_deliveries, public.lobby_beacons,
    public.member_badges, public.member_beacon_opt_outs, public.member_leaderboard_opt_outs,
    public.member_voice_seeding_stats, public.steam_member_erasure_fences, public.steam_member_games,
    public.steam_member_links, public.voice_create_reservation_deletions, public.voice_seeding_daily,
    public.voice_spark_events
TO two_bot_migrator_ro;
GRANT USAGE, SELECT ON SEQUENCE public.voice_spark_events_id_seq TO two_bot_runtime;
GRANT SELECT ON web_v1.guild_game_activity, web_v1.member_voice_seeding,
    web_v1.voice_seeding_guild_summary, web_v1.voice_seeding_leaderboard TO two_web_reader;
