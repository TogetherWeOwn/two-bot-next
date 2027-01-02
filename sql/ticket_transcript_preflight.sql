-- Read-only counts for the release that adds migration 0514, and for a rollback
-- from it. No row names a server, a ticket or a member, and no column holds what
-- anyone wrote. It also runs before that migration.
--   psql -X -v v12_effective_at=2026-12-02T10:21:42Z -f sql/ticket_transcript_preflight.sql
-- docs/runbook.md, "Before migration 0514 and any rollback past it", says what
-- each result allows.
--
-- 1. Transcripts by the cleanup rule that deletes them
-- previously_due: told 90 days, saved before v12. The release before 0514
--   already deletes these when they are due.
-- newly_affected: told 90 days, saved since v12. That release keeps them for two
--   years. Migration 0514's release deletes them 90 days after close.
-- two_years: told two years.
-- undecided: a notice is recorded, but not that it arrived. No cleanup deletes
--   these. Expect 0.
-- without_receipt: nothing recorded proves that the notice arrived. Releases
--   before 0514 recorded nothing, so all of their tickets count here.
-- earliest_deadline: when the first promised period ends. Cleanup keeps the
--   transcript until then.
-- overdue: what the next cleanup after the rollout deletes.
--
-- 2. Opening notices of all tickets, whether or not they have a transcript
-- legacy_no_receipt: opened by a release before 0514, which stored no receipt.
--   It could only say 90 days. Nothing is left to settle.
-- legacy_opening: such a release has not finished this opening.
-- not_sent: a period is recorded, and no send has started.
-- unanswered: a send started, and Discord's answer is missing.
-- delivered: Discord's receipt is stored.
-- undone: the opening was undone before anyone could use the ticket.
-- unresolved: what recovery still has to settle. Expect 0.
-- interrupted: unresolved for 15 minutes or longer, so not just in progress.
--
-- 3. Deadlines that a rollback to a release before 0514 can break
-- member_deletions, server_purges: 72 hours after the request or the removal. A
--   server that came back has no deadline. Its row in the queue starts with
--   'returned:' until the next retention run.
-- transcripts: 90 days after close, for the newly_affected transcripts. That
--   release does not delete these.
-- earliest: all three together.
-- earliest_deadline: the first one, also if it has passed.
-- overdue: how many have passed.
-- next_deadline: the first one that has not passed. Empty if there is none.
--
-- 4. When this ran, how many ticket channels a history backfill has read, and
--   when one last stored a page. Expect 0 channels.
--
-- 5. Servers that came back after their 72 hours. Nothing is left to delete for
--   them. The next retention run raises the alert and deletes the row.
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
    -- PostgreSQL ends two years from 29 February on 28 February. The promise ends
    -- when 1 March begins. Cleanup compares in whole milliseconds.
    SELECT name, unproven,
           CASE name
               WHEN 'undecided' THEN NULL
               WHEN 'two_years' THEN CASE
                   WHEN to_char(at, 'MM-DD') = '02-29' THEN date_trunc('day', at) + interval '2 years 1 day'
                   ELSE at + interval '2 years'
               END
               ELSE ninety_days
           END AS deadline,
           CASE name
               WHEN 'undecided' THEN false
               WHEN 'two_years' THEN at < date_trunc('milliseconds', now()) - interval '2 years'
               ELSE ninety_days <= now()
           END AS overdue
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

WITH notices AS (
    SELECT CASE
               WHEN terms IS NULL AND status = 'creating' THEN 'legacy_opening'
               WHEN terms IS NULL THEN 'legacy_no_receipt'
               WHEN receipt = 'unknown' THEN 'unanswered'
               WHEN receipt IS NOT NULL THEN 'delivered'
               WHEN status IN ('cleanup_pending', 'closed') THEN 'undone'
               ELSE 'not_sent'
           END AS name,
           NOT EXISTS (SELECT FROM public.ticket_transcripts AS tt WHERE tt.ticket_id = id) AS without_transcript,
           created_at::timestamptz <= now() - interval '15 minutes' AS waited
    FROM (SELECT id, status, created_at, to_jsonb(t) ->> 'transcript_notice' AS terms,
                 to_jsonb(t) ->> 'transcript_notice_receipt' AS receipt
          FROM public.tickets AS t) AS tickets
)
SELECT name AS notices,
       count(notices.name) AS total,
       count(*) FILTER (WHERE without_transcript) AS without_transcript,
       count(notices.name) FILTER (WHERE unsettled) AS unresolved,
       count(*) FILTER (WHERE unsettled AND waited) AS interrupted
FROM (VALUES (1, 'legacy_no_receipt', false), (2, 'legacy_opening', true), (3, 'not_sent', true),
             (4, 'unanswered', true), (5, 'delivered', false), (6, 'undone', false)) AS groups (position, name, unsettled)
LEFT JOIN notices USING (name)
GROUP BY position, name
ORDER BY position;

WITH deadlines AS (
    SELECT 1 AS position, requested_at + interval '72 hours' AS deadline
    FROM public.retention_deletion_requests WHERE status = 'pending'
    UNION ALL
    SELECT 2, enqueued_at + interval '72 hours'
    FROM public.retention_guild_purge_queue WHERE NOT starts_with(guild_id, 'returned:')
    UNION ALL
    SELECT 3, COALESCE(t.closed_at::timestamptz + interval '2160 hours', tt.purge_after::timestamptz)
    FROM public.ticket_transcripts AS tt
    JOIN public.tickets AS t ON t.id = tt.ticket_id
    WHERE tt.created_at::timestamptz >= :'v12_effective_at'::timestamptz
      AND to_jsonb(t) ->> 'transcript_notice' IS DISTINCT FROM '2 years'
)
SELECT name AS deadlines,
       count(deadline) AS pending,
       to_char(min(deadline), 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') AS earliest_deadline,
       count(*) FILTER (WHERE deadline <= now()) AS overdue,
       to_char(min(deadline) FILTER (WHERE deadline > now()), 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') AS next_deadline
FROM (VALUES (1, 'member_deletions'), (2, 'server_purges'), (3, 'transcripts'), (4, 'earliest')) AS groups (position, name)
LEFT JOIN deadlines ON deadlines.position = groups.position OR name = 'earliest'
GROUP BY groups.position, name
ORDER BY groups.position;

SELECT to_char(now(), 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') AS as_of,
       count(*) FILTER (WHERE family IN (
           SELECT 'history-metadata:' || guild_id || ':' || COALESCE(channel_id, to_jsonb(t) ->> 'protected_channel_id')
           FROM public.tickets AS t)) AS ticket_channels_read,
       to_char(max(updated_at), 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"') AS last_history_page
FROM public.backfill_cursors
WHERE family LIKE 'history-metadata:%';

SELECT count(*) AS late_returns
FROM public.retention_guild_purge_queue WHERE starts_with(guild_id, 'returned:late:');

ROLLBACK;
