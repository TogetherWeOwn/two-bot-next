-- Beacon receipts and member preferences use the types and constraints from
-- B2's 0483_voice_seeding_incentives.sql. The settings relation is an explicit
-- runtime prerequisite and is not part of that migration.
CREATE TABLE lobby_beacon_settings (
  guild_id text PRIMARY KEY, beacon_channel_id text NOT NULL, opt_in_role_id text NOT NULL,
  auto_beacon_enabled boolean NOT NULL, excluded_channel_ids text[] NOT NULL,
  solo_dwell_seconds integer NOT NULL, ping_cooldown_seconds integer NOT NULL
);
CREATE TABLE member_beacon_opt_outs (
  guild_id text NOT NULL, member_id text NOT NULL, opted_out_at timestamptz NOT NULL,
  PRIMARY KEY (guild_id, member_id)
);
CREATE TABLE privacy_opt_outs (guild_id text NOT NULL, member_id text NOT NULL);
CREATE TABLE privacy_opt_out_audit (
  guild_id text NOT NULL, member_id text NOT NULL, opted_out_at timestamptz NOT NULL
);
CREATE TABLE retention_deletion_requests (guild_id text, user_id text, status text);
CREATE TABLE lobby_beacons (
  id text PRIMARY KEY, guild_id text NOT NULL, voice_channel_id text NOT NULL,
  starter_id text NOT NULL, text_channel_id text NOT NULL, message_id text NOT NULL,
  status text NOT NULL CHECK (status IN ('open', 'closed')),
  pinged_role boolean NOT NULL DEFAULT false, created_at timestamptz NOT NULL DEFAULT now(),
  peak_humans integer NOT NULL DEFAULT 1 CHECK (peak_humans >= 1),
  sparked boolean NOT NULL DEFAULT false, closed_at timestamptz,
  CHECK ((status = 'closed') = (closed_at IS NOT NULL)),
  CHECK (closed_at >= created_at)
);
CREATE UNIQUE INDEX beacon_by_voice ON lobby_beacons(guild_id, voice_channel_id) WHERE status='open';
CREATE UNIQUE INDEX beacon_by_starter ON lobby_beacons(guild_id, starter_id) WHERE status='open';
INSERT INTO lobby_beacon_settings VALUES
  ('1', '2', '3', true, '{90}', 75, 1800),
  ('2', '2', '3', false, '{}', 75, 1800),
  ('3', '2', '3', true, '{}', 75, 1800),
  ('4', '0', '3', true, '{}', 75, 1800),
  ('5', '2', '3', true, '{}', -1, 1800),
  ('6', '2', '3', true, '{0}', 75, 1800);
INSERT INTO member_beacon_opt_outs (guild_id, member_id, opted_out_at) VALUES ('1', '91', now());
INSERT INTO retention_deletion_requests VALUES ('1', '92', 'pending');
