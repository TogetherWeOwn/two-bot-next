-- One row per piece of a packed block. A block is one guild's finished days across every history table.
-- PLAIN keeps Postgres from splitting a piece again or trying to squeeze bytes that are already squeezed.
CREATE TABLE packed_history (
  guild_id  text     NOT NULL,
  first_day date     NOT NULL,
  piece     smallint NOT NULL,
  last_day  date     NOT NULL,
  body      bytea    NOT NULL,
  PRIMARY KEY (guild_id, first_day, piece)
);
ALTER TABLE packed_history ALTER COLUMN body SET STORAGE PLAIN;
