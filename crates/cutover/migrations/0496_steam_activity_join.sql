-- Bot-owned Steam snapshots. Access is scoped by the bot database role plan.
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
        REFERENCES steam_member_links (guild_id, discord_user_id) ON DELETE CASCADE
);

-- A new opted-in link must be newer than this cutoff. Store only a digest.
CREATE TABLE steam_member_erasure_fences (
    guild_id TEXT NOT NULL,
    member_key BYTEA NOT NULL CHECK (octet_length(member_key) = 32),
    erased_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (guild_id, member_key)
);
