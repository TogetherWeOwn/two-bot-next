-- Supply the activation schema until it is shipped by the voice seeding migrations.
CREATE TABLE IF NOT EXISTS lobby_beacon_settings (
    guild_id text PRIMARY KEY,
    beacon_channel_id text NOT NULL,
    opt_in_role_id text NOT NULL,
    auto_beacon_enabled boolean NOT NULL,
    excluded_channel_ids text[] NOT NULL,
    solo_dwell_seconds integer NOT NULL,
    ping_cooldown_seconds integer NOT NULL
);

CREATE TABLE IF NOT EXISTS lobby_beacons (
    id text PRIMARY KEY,
    guild_id text NOT NULL,
    voice_channel_id text NOT NULL,
    starter_id text NOT NULL,
    text_channel_id text NOT NULL,
    message_id text NOT NULL,
    status text NOT NULL,
    peak_humans integer NOT NULL,
    sparked boolean NOT NULL,
    created_at timestamptz NOT NULL
);

INSERT INTO lobby_beacon_settings (
    guild_id, beacon_channel_id, opt_in_role_id, auto_beacon_enabled,
    excluded_channel_ids, solo_dwell_seconds, ping_cooldown_seconds
) VALUES ('1', '2', '3', true, '{}', 75, 1800);
