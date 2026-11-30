CREATE SCHEMA bot_v1;
CREATE TABLE fixture_contract (version TEXT, applied_at TIMESTAMPTZ);
INSERT INTO fixture_contract VALUES ('1.0', now());
CREATE TABLE fixture_links (
    discord_user_id TEXT PRIMARY KEY,
    steam_id64 TEXT NOT NULL,
    linked_at TIMESTAMPTZ NOT NULL DEFAULT now() - INTERVAL '30 days',
    profile_public BOOLEAN,
    last_synced_at TIMESTAMPTZ,
    opted_in BOOLEAN NOT NULL DEFAULT true
);
CREATE TABLE fixture_games (
    discord_user_id TEXT NOT NULL REFERENCES fixture_links ON DELETE CASCADE,
    app_id BIGINT NOT NULL,
    playtime_forever_min INTEGER NOT NULL,
    playtime_2w_min INTEGER,
    last_played_at TIMESTAMPTZ,
    PRIMARY KEY (discord_user_id, app_id)
);

CREATE VIEW bot_v1.member_steam_link AS
SELECT discord_user_id, steam_id64, linked_at, profile_public, last_synced_at,
       true AS appended_column
FROM fixture_links WHERE opted_in;
CREATE VIEW bot_v1.member_steam_games AS
SELECT discord_user_id, app_id, playtime_forever_min, playtime_2w_min, last_played_at
FROM fixture_games JOIN fixture_links USING (discord_user_id) WHERE opted_in;
CREATE VIEW bot_v1.contract_meta AS SELECT version, applied_at FROM fixture_contract;

DO $$ BEGIN CREATE ROLE two_bot_reader NOLOGIN;
EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$;
GRANT USAGE ON SCHEMA bot_v1 TO two_bot_reader;
GRANT SELECT ON bot_v1.contract_meta, bot_v1.member_steam_link, bot_v1.member_steam_games
    TO two_bot_reader;

INSERT INTO fixture_links (discord_user_id, steam_id64, profile_public, last_synced_at) VALUES
    ('123456789012345678', '76561198000000001', true, now()),
    ('123456789012345679', '76561198000000002', NULL, NULL),
    ('123456789012345680', '76561198000000003', false, now()),
    ('123456789012345681', '76561198000000004', true, now());
INSERT INTO fixture_games VALUES
    ('123456789012345678', 10, 230, 45, now()),
    ('123456789012345679', 10, 70, NULL, NULL),
    ('123456789012345680', 20, 30, 0, NULL),
    ('123456789012345681', 20, 80, 20, now());
