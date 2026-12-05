CREATE TABLE music_playlists (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    guild_id TEXT NOT NULL,
    owner_user_id TEXT NOT NULL,
    name TEXT COLLATE "C" NOT NULL CHECK (char_length(name) BETWEEN 1 AND 100),
    created_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    UNIQUE (guild_id, owner_user_id, name)
);

CREATE TABLE music_playlist_items (
    playlist_id BIGINT NOT NULL REFERENCES music_playlists(id) ON DELETE CASCADE,
    position INTEGER NOT NULL CHECK (position BETWEEN 1 AND 1000),
    recording_mbid UUID NOT NULL,
    PRIMARY KEY (playlist_id, position)
);
