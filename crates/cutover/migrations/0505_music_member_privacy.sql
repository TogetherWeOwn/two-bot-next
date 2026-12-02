CREATE TABLE music_favorites (
    guild_id TEXT NOT NULL,
    member_user_id TEXT NOT NULL,
    recording_mbid UUID NOT NULL,
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    UNIQUE (guild_id, member_user_id, recording_mbid)
);

CREATE TABLE music_member_settings (
    guild_id TEXT NOT NULL,
    member_user_id TEXT NOT NULL,
    show_name BOOLEAN NOT NULL DEFAULT FALSE,
    PRIMARY KEY (guild_id, member_user_id)
);

CREATE TABLE music_member_erasure_fences (
    guild_id TEXT NOT NULL,
    member_key BYTEA NOT NULL CHECK (octet_length(member_key) = 32),
    fenced_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (guild_id, member_key)
);
