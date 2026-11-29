-- Dormant Voice Seeding storage. No capture, backfill, or publication is enabled.
-- Widen the existing, stricter source check without rescanning the audit log.
ALTER TABLE xp_awards DROP CONSTRAINT xp_awards_source_check;
ALTER TABLE xp_awards ADD CONSTRAINT xp_awards_source_check
    CHECK (source IN ('message', 'voice', 'voice_solo', 'voice_spark', 'decay')) NOT VALID;

CREATE TABLE voice_seeding_daily (
    guild_id TEXT NOT NULL,
    member_id TEXT NOT NULL,
    utc_day DATE NOT NULL,
    season_id TEXT NOT NULL,
    eligible_solo_seconds INTEGER NOT NULL DEFAULT 0 CHECK (eligible_solo_seconds BETWEEN 0 AND 86400),
    solo_xp_awarded INTEGER NOT NULL DEFAULT 0 CHECK (solo_xp_awarded BETWEEN 0 AND 180),
    sparks_started INTEGER NOT NULL DEFAULT 0 CHECK (sparks_started BETWEEN 0 AND 3),
    sparks_joined INTEGER NOT NULL DEFAULT 0 CHECK (sparks_joined BETWEEN 0 AND 3),
    boost_xp_awarded INTEGER NOT NULL DEFAULT 0 CHECK (boost_xp_awarded BETWEEN 0 AND 60),
    qualified_starter_day BOOLEAN NOT NULL DEFAULT FALSE,
    last_solo_flush_end_ms BIGINT,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (guild_id, member_id, utc_day),
    CHECK (sparks_started + sparks_joined <= 3),
    CHECK (qualified_starter_day = (eligible_solo_seconds >= 900 OR sparks_started > 0))
);

CREATE INDEX voice_seeding_daily_season_idx
    ON voice_seeding_daily (guild_id, season_id, member_id);

CREATE INDEX voice_seeding_daily_qualified_idx
    ON voice_seeding_daily (guild_id, member_id, utc_day) WHERE qualified_starter_day;

CREATE TABLE voice_spark_events (
    id BIGSERIAL PRIMARY KEY,
    idempotency_key TEXT NOT NULL,
    guild_id TEXT NOT NULL,
    season_id TEXT NOT NULL,
    channel_id TEXT NOT NULL,
    starter_id TEXT NOT NULL,
    joiner_id TEXT NOT NULL,
    pair_low_id TEXT NOT NULL,
    pair_high_id TEXT NOT NULL,
    solo_wait_seconds INTEGER NOT NULL CHECK (solo_wait_seconds >= 120),
    overlap_seconds INTEGER NOT NULL CHECK (overlap_seconds >= 300),
    starter_xp INTEGER NOT NULL CHECK (starter_xp >= 0),
    joiner_xp INTEGER NOT NULL CHECK (joiner_xp >= 0),
    occurred_at TIMESTAMPTZ NOT NULL,
    recorded_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    UNIQUE (guild_id, idempotency_key),
    CHECK ((length(pair_low_id), pair_low_id COLLATE "C")
        < (length(pair_high_id), pair_high_id COLLATE "C")),
    CHECK ((starter_id = pair_low_id AND joiner_id = pair_high_id)
        OR (joiner_id = pair_low_id AND starter_id = pair_high_id))
);

CREATE INDEX voice_spark_events_pair_idx
    ON voice_spark_events (guild_id, pair_low_id, pair_high_id, occurred_at DESC);
CREATE INDEX voice_spark_events_starter_idx
    ON voice_spark_events (guild_id, starter_id, occurred_at DESC);
CREATE INDEX voice_spark_events_joiner_idx
    ON voice_spark_events (guild_id, joiner_id, occurred_at DESC);
CREATE INDEX voice_spark_events_expiry_idx ON voice_spark_events (occurred_at);

CREATE TABLE member_voice_seeding_stats (
    guild_id TEXT NOT NULL,
    member_id TEXT NOT NULL,
    rooms_sparked_lifetime INTEGER NOT NULL DEFAULT 0 CHECK (rooms_sparked_lifetime >= 0),
    sparks_joined_lifetime INTEGER NOT NULL DEFAULT 0 CHECK (sparks_joined_lifetime >= 0),
    current_streak_days INTEGER NOT NULL DEFAULT 0 CHECK (current_streak_days >= 0),
    best_streak_days INTEGER NOT NULL DEFAULT 0 CHECK (best_streak_days >= current_streak_days),
    last_qualified_day DATE,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (guild_id, member_id)
);

CREATE TABLE member_badges (
    guild_id TEXT NOT NULL,
    member_id TEXT NOT NULL,
    badge_key TEXT NOT NULL,
    granted_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    source_window TEXT NOT NULL,
    PRIMARY KEY (guild_id, member_id, badge_key)
);

CREATE TABLE lobby_beacons (
    id TEXT PRIMARY KEY,
    guild_id TEXT NOT NULL,
    voice_channel_id TEXT NOT NULL,
    text_channel_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    starter_id TEXT NOT NULL,
    game TEXT,
    note TEXT CHECK (char_length(note) <= 140),
    status TEXT NOT NULL CHECK (status IN ('open', 'closed')),
    pinged_role BOOLEAN NOT NULL DEFAULT FALSE,
    peak_humans INTEGER NOT NULL DEFAULT 1 CHECK (peak_humans >= 1),
    sparked BOOLEAN NOT NULL DEFAULT FALSE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    closed_at TIMESTAMPTZ,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    CHECK ((status = 'closed') = (closed_at IS NOT NULL)),
    CHECK (closed_at >= created_at)
);

CREATE UNIQUE INDEX lobby_beacons_open_channel_idx
    ON lobby_beacons (guild_id, voice_channel_id) WHERE status = 'open';
CREATE UNIQUE INDEX lobby_beacons_open_starter_idx
    ON lobby_beacons (guild_id, starter_id) WHERE status = 'open';
CREATE INDEX lobby_beacons_starter_idx ON lobby_beacons (guild_id, starter_id, created_at DESC);
CREATE INDEX lobby_beacons_closed_expiry_idx ON lobby_beacons (closed_at) WHERE status = 'closed';

CREATE TABLE member_beacon_opt_outs (
    guild_id TEXT NOT NULL,
    member_id TEXT NOT NULL,
    opted_out_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (guild_id, member_id)
);

CREATE TABLE member_leaderboard_opt_outs (
    guild_id TEXT NOT NULL,
    member_id TEXT NOT NULL,
    opted_out_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (guild_id, member_id)
);
