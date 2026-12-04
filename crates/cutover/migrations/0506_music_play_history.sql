CREATE TABLE music_play_history (
    guild_id TEXT NOT NULL,
    recording_mbid UUID NOT NULL,
    requester_user_id TEXT,
    played_at TIMESTAMPTZ NOT NULL,
    source TEXT NOT NULL CHECK (source IN ('queue', 'similar', 'radio')),
    play_id UUID NOT NULL,
    PRIMARY KEY (guild_id, played_at, play_id),
    CHECK (requester_user_id IS NULL OR source = 'queue')
);
