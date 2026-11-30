-- Bot-owned snapshots of the home guild's opted-in Steam links and library.
-- Only the scoped database role plan grants access. No web_v1 exposure.
CREATE TABLE steam_member_links (
    guild_id TEXT NOT NULL,
    discord_user_id TEXT NOT NULL,
    steam_id64 TEXT NOT NULL,
    linked_at TIMESTAMPTZ NOT NULL,
    profile_public BOOLEAN,
    last_synced_at TIMESTAMPTZ,
    PRIMARY KEY (guild_id, discord_user_id)
);

CREATE TABLE steam_member_games (
    guild_id TEXT NOT NULL,
    discord_user_id TEXT NOT NULL,
    app_id BIGINT NOT NULL CHECK (app_id BETWEEN 1 AND 4294967295),
    playtime_forever_min INTEGER NOT NULL CHECK (playtime_forever_min >= 0),
    playtime_2w_min INTEGER CHECK (playtime_2w_min >= 0),
    last_played_at TIMESTAMPTZ,
    PRIMARY KEY (guild_id, discord_user_id, app_id),
    FOREIGN KEY (guild_id, discord_user_id)
        REFERENCES steam_member_links (guild_id, discord_user_id)
);

-- A Steam-specific erasure cutoff. No raw member ID or Steam data is kept.
-- A subsequent explicitly opted-in web link must be newer than this cutoff.
CREATE TABLE steam_member_erasure_fences (
    guild_id TEXT NOT NULL,
    member_key BYTEA NOT NULL CHECK (octet_length(member_key) = 32),
    erased_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (guild_id, member_key)
);
