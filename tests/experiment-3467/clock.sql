-- The replay runs faster than real time, so columns the server clock fills hold the wrong moment, and rows of the
-- three writers interleave in the wrong order. Put back what the live bot would store. Every column here has a fixed
-- width or a fixed text length, so today's sizes don't change. Only the packed copy feels it, because real clocks are
-- harder to squeeze than one repeated instant.
--   channel activity: a batch closes one second after its first row, or at 128 rows
--   voice and presence: a tick every five seconds
--   everything the gateway writes: a few milliseconds after the dispatch
CREATE FUNCTION pg_temp.noise(seed text, most int) RETURNS interval LANGUAGE sql IMMUTABLE
  AS $$ SELECT (hashtextextended(seed, 3467) & 2147483647) % (most * 1000) * interval '1 microsecond' $$;
BEGIN;
ALTER TABLE event_store DISABLE TRIGGER USER;
UPDATE event_store SET received_at = event_time + interval '2 ms' + pg_temp.noise(id::text, 16)
WHERE dedup_key NOT LIKE 'gateway:%';
UPDATE event_store SET received_at = date_bin('5 seconds', event_time + interval '70 ms', '2026-01-01 00:00:01.234567+00')
  + interval '5 s' + pg_temp.noise(date_bin('5 seconds', event_time + interval '70 ms', '2026-01-01 00:00:01.234567+00')::text, 6)
WHERE dedup_key LIKE 'voice-presence:%';
DO $$
DECLARE r record; opened timestamptz; held int := 0; stored timestamptz;
BEGIN
  FOR r IN SELECT id, event_time + interval '20 ms' + pg_temp.noise(id::text, 100) AS arrived FROM event_store
           WHERE dedup_key LIKE 'activity:message:%' ORDER BY 2 LOOP
    IF opened IS NULL OR r.arrived > opened + interval '1 s' OR held = 128 THEN
      opened := r.arrived; held := 0; stored := opened + interval '1 s' + pg_temp.noise(r.id::text || 'b', 6);
    END IF;
    held := held + 1;
    UPDATE event_store SET received_at = stored WHERE id = r.id;
  END LOOP;
END $$;
UPDATE event_store SET id = id + 1000000000;
UPDATE event_store e SET id = n.at FROM (SELECT id, row_number() OVER (ORDER BY received_at, event_time, id) AS at FROM event_store) n
WHERE e.id = n.id;
ALTER TABLE event_store ENABLE TRIGGER USER;
UPDATE events SET recorded_at = date_trunc('milliseconds', occurred_at + interval '2 ms' + pg_temp.noise(idempotency_key, 16));
UPDATE community_facts SET recorded_at = to_char((occurred_at::timestamptz + interval '2 ms' + pg_temp.noise(idempotency_key, 16)) AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"');
UPDATE operational_audit_log SET created_at = occurred_at + interval '2 ms' + pg_temp.noise(entry_id, 16);
UPDATE rollback_journal j SET recorded_at = e.recorded_at FROM events e WHERE j.table_name = 'events' AND e.id = j.row_identity::bigint;
COMMIT;
