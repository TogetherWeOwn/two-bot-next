-- Unpack every block first. This refuses to throw history away.
DO $$ BEGIN
  IF EXISTS (SELECT FROM packed_history WHERE guild_id <> '') THEN
    RAISE EXCEPTION 'unpack every block before removing the table';
  END IF;
END $$;
DROP TABLE packed_history;
