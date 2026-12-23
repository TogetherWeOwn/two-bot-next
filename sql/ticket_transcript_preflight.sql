-- Read-only counts for the release that adds migration 0514. No row names a
-- server, a ticket or a member, and no column holds what anyone wrote. It also
-- runs before that migration.
--   psql -X -v v12_effective_at=2026-12-02T10:21:42Z -f sql/ticket_transcript_preflight.sql
--
-- previously_due: told 90 days, saved before v12. The release before 0514
--   already deletes these when they are due.
-- newly_affected: told 90 days, saved since v12. That release keeps them for two
--   years. Migration 0514's release deletes them 90 days after close.
-- two_years: told two years.
-- undecided: a notice is recorded, but not that it arrived. No cleanup deletes
--   these. Expect 0.
-- without_receipt: nothing recorded proves that the notice arrived. Releases
--   before 0514 recorded nothing, so all of their tickets count here.
-- overdue: what the next cleanup after the rollout deletes.
\set ON_ERROR_STOP on
BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;
SET LOCAL search_path = pg_catalog, pg_temp;
SET LOCAL statement_timeout = '15s';
SET LOCAL lock_timeout = '2s';
SET LOCAL row_security = off;
SET LOCAL timezone = 'UTC';

WITH closed AS (
    SELECT to_jsonb(t) ->> 'transcript_notice' AS terms,
           COALESCE(to_jsonb(t) ->> 'transcript_notice_receipt', 'unknown') = 'unknown' AS unproven,
           tt.created_at::timestamptz < :'v12_effective_at'::timestamptz AS before_v12,
           COALESCE(t.closed_at, tt.created_at)::timestamptz AS at,
           COALESCE(t.closed_at::timestamptz + interval '2160 hours', tt.purge_after::timestamptz) AS ninety_days
    FROM public.ticket_transcripts AS tt
    JOIN public.tickets AS t ON t.id = tt.ticket_id
), named AS (
    SELECT *, CASE
               WHEN terms IS NOT NULL AND unproven THEN 'undecided'
               WHEN terms = '2 years' THEN 'two_years'
               WHEN before_v12 THEN 'previously_due'
               ELSE 'newly_affected'
           END AS name
    FROM closed
), due AS (
    SELECT name, unproven,
           CASE name WHEN 'undecided' THEN NULL WHEN 'two_years' THEN at + interval '2 years' ELSE ninety_days END AS deadline,
           CASE name WHEN 'undecided' THEN false WHEN 'two_years' THEN at < now() - interval '2 years' ELSE ninety_days <= now() END AS overdue
    FROM named
)
SELECT name AS transcripts,
       count(due.name) AS total,
       count(*) FILTER (WHERE unproven) AS without_receipt,
       to_char(min(deadline), 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') AS earliest_deadline,
       count(*) FILTER (WHERE overdue) AS overdue
FROM (VALUES (1, 'previously_due'), (2, 'newly_affected'), (3, 'two_years'), (4, 'undecided')) AS groups (position, name)
LEFT JOIN due USING (name)
GROUP BY position, name
ORDER BY position;

ROLLBACK;
